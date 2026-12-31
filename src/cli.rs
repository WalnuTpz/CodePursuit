mod approval;
#[path = "verification_file_ui.rs"]
mod file_checks;
pub(crate) mod partial;
mod run_input;
#[cfg(test)]
mod run_input_tests;
mod verification;
pub use run_input::RunInputFailure;

use crate::coding_child::{CodingChildPrompt, CodingChildPromptUpdate, CodingChildResponse};
use crate::config_change::{ConfigurationCandidate, PreparedConfiguration};
use crate::input::autosave::{ComposerAutosave, ComposerAutosaveStatus};
use crate::input::image::{self, ImageCommand};
use crate::input::image_transform::PngPreview;
use crate::input::{
    AttachmentCommand, DraftCommand, InteractiveInputSnapshot, MaterialCommand,
    RecoveryEditSnapshot, answer_command, attachment_command, chinese_ui, draft_command,
    interactive_attachment_path, material_command, parse_attachment_line_range,
    preview_attachment_lines, ui_text,
};
use crate::interface::{
    InterfaceCauseClass, InterfaceProblem, MAX_INTERFACE_JSONL_BYTES, RECOVERY_REMEDIATION,
    RuntimeCommand, SnapshotTurnState, UserInteractionSnapshot, validate_approval_rejection_note,
};
use crate::owner::{
    BoundedLine, CancellableProviderPort, DirectReviewRequest, ForkCommand, LiveSignalStats,
    OwnerAction, OwnerAdapter, OwnerControl, OwnerEvent, ProcessLiveOutput, ProcessOutputOwner,
    QueuedInput, RewindRequest, RunExit, SessionDestination, SessionForkSource,
    can_resume_follow_ups, compact_focus, fork_request_preview, generated_checkpoint_id,
    input_draft_save_problem, parse_fork_command, parse_local_shell_submission,
    parse_rewind_command, read_bounded_line, select_fork_request, serve_owner, sync_follow_ups,
    turn_in_progress,
};
use crate::rewind::{rewind_coverage_label, rewind_state_label};
use crate::task_wait::{LocalTaskWait, TaskWaitUpdate};
use crate::terminal_text::{single_line_terminal_text, terminal_text};
use crate::{
    ChangeListing, ChangePatch, ChangeScope, ContextDispatchKindView, EffectRecoveryView,
    ModelAttemptOutcomeView, PROCESS_RUN_OPERATION, PermissionRuleView, ProductView,
    ProductViewContent, ProductViewItem, RecordedVerification, RewindOutcome, RewindPlan,
    SessionRuntime, TaskPlanStepStatusView, ToolPrincipalKindView, ToolView, ToolViewState,
    UsageFinalityView, UsageSourceView, VERIFICATION_RUN_OPERATION, WORKSPACE_DELETE_OPERATION,
    WORKSPACE_MOVE_OPERATION, WORKSPACE_PATCH_OPERATION, WORKSPACE_WRITE_OPERATION,
    list_workspace_changes, managed_mutation_history, read_workspace_change,
    recorded_verifications, write_managed_history,
};
use codepursuit_core::{
    BUILTIN_TOOL_PRINCIPAL_ID_V1, InputAttachmentPath, InputAttachmentSelection, InputConsumption,
    IntentDigest, MAX_CONTEXT_FRAGMENT_BYTES, MAX_INPUT_MATERIAL_BYTES, PendingTurnGuidance,
};
use codepursuit_platform::{ProcessCancellation, ProcessOutputChunk};
use codepursuit_protocol::{
    ApprovalDecision, CanonicalToolOutcome, CommandId, EffectId, EventSequence, ModelAttemptId,
    ProviderLiveSignal, SessionId, ToolCallId, ToolOutputStream, ToolResultSensitivity, TurnId,
    WorkspaceId,
};
use codepursuit_storage::{
    Checkpoint, InputAttempt, RecoveredInput, RecoveredInputState, SessionForkRequest,
    SessionInputDraft,
};
use signal_hook::{consts::SIGINT, flag, low_level};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

const MAX_TERMINAL_TOOL_SUMMARY: usize = 24;
// A line terminator is framing, not part of the material's 8 MiB allowance.
const MAX_CLI_MATERIAL_BYTES: usize = MAX_INPUT_MATERIAL_BYTES;
const CLI_ACTIVITY_TICK: Duration = Duration::from_secs(1);
const CLI_ACTIVITY_REPORT_AFTER: Duration = Duration::from_secs(15);

fn format_cli_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        let minutes = seconds / 60;
        let seconds = seconds % 60;
        if minutes < 60 {
            format!("{minutes}m {seconds:02}s")
        } else {
            format!("{}h {:02}m {:02}s", minutes / 60, minutes % 60, seconds)
        }
    }
}

fn parse_approval_response(input: &str) -> Option<(ApprovalDecision, Option<String>)> {
    match input {
        "allow" => Some((ApprovalDecision::AllowOnce, None)),
        "deny" => Some((ApprovalDecision::Deny, None)),
        _ => {
            let note = input.strip_prefix("deny:")?;
            let note = note.strip_prefix(' ').unwrap_or(note);
            let rejection_note = (!note.trim().is_empty()).then(|| note.to_owned());
            Some((ApprovalDecision::Deny, rejection_note))
        }
    }
}

fn cli_permission_mode_name(mode: crate::SessionApproval) -> &'static str {
    match mode {
        crate::SessionApproval::Ask => "ask",
        crate::SessionApproval::Auto => "auto",
        crate::SessionApproval::Full => "full",
        crate::SessionApproval::Interactive => "interactive",
        crate::SessionApproval::AllowOnce => "allow_once",
        crate::SessionApproval::Deny => "deny",
        crate::SessionApproval::RequireResponse => "external",
    }
}

fn cli_permission_mode_scope(mode: crate::SessionApproval) -> &'static str {
    match mode {
        crate::SessionApproval::Ask => {
            "Workspace defaults run; other authorized requests ask for approval"
        }
        crate::SessionApproval::Auto => {
            "Workspace defaults run; eligible Host/web requests use bounded review"
        }
        crate::SessionApproval::Full => {
            "authorized intents run without prompting; default processes use Guarded Host"
        }
        crate::SessionApproval::Interactive => "legacy interactive approval",
        crate::SessionApproval::AllowOnce => "legacy one-time approval policy",
        crate::SessionApproval::Deny => "legacy deny policy",
        crate::SessionApproval::RequireResponse => "legacy external approval channel",
    }
}

fn permission_rule_lifetime_label(lifetime: &str) -> &str {
    match lifetime {
        "current_open_session" => "until this Session closes",
        other => other,
    }
}

fn write_permission_rule(output: &mut dyn Write, rule: &PermissionRuleView) -> io::Result<()> {
    let principal_kind = match rule.principal_kind {
        ToolPrincipalKindView::Builtin => "builtin",
        ToolPrincipalKindView::Skill => "skill",
        ToolPrincipalKindView::Hook => "hook",
        ToolPrincipalKindView::Mcp => "MCP",
        ToolPrincipalKindView::Lsp => "LSP",
        ToolPrincipalKindView::RuntimeSubagent => "runtime subagent",
    };
    writeln!(
        output,
        "{} · exact local stdio MCP call",
        terminal_text(&rule.id)
    )?;
    writeln!(
        output,
        "  source: your approval {} in Turn {}",
        terminal_text(rule.source_approval_id.as_str()),
        terminal_text(rule.source_turn_id.as_str())
    )?;
    writeln!(
        output,
        "  principal: {principal_kind}/{}",
        terminal_text(&rule.principal_id)
    )?;
    writeln!(
        output,
        "  Workspace: {}",
        terminal_text(rule.workspace_id.as_str())
    )?;
    writeln!(output, "  operation: {}", terminal_text(&rule.operation))?;
    writeln!(
        output,
        "  exact arguments: {}",
        terminal_text(&rule.arguments)
    )?;
    write_permission_values(
        output,
        "resources",
        &visible_approval_resources(&rule.resources),
    )?;
    write_permission_values(output, "egress destinations", &rule.egress_destinations)?;
    write_permission_values(output, "effect recovery", &rule.effect_recovery)?;
    writeln!(
        output,
        "  lifetime: {}; repeats may have side effects",
        terminal_text(permission_rule_lifetime_label(&rule.lifetime))
    )?;
    writeln!(
        output,
        "  cleared on Session close, MCP registry replacement, or permission/Provider/model binding change"
    )?;
    Ok(())
}

fn write_permission_values(
    output: &mut dyn Write,
    label: &str,
    values: &[String],
) -> io::Result<()> {
    if values.is_empty() {
        writeln!(output, "  {label}: none")
    } else {
        for value in values {
            writeln!(output, "  {label}: {}", terminal_text(value))?;
        }
        Ok(())
    }
}

fn cli_collaboration_mode_name(
    mode: codepursuit_storage::SessionCollaborationMode,
) -> &'static str {
    crate::product::collaboration_mode_name(mode)
}

pub(crate) fn reduced_motion() -> bool {
    std::env::var_os("CODEPURSUIT_REDUCED_MOTION").is_some_and(|value| value == "1")
}

pub(crate) fn is_skill_input(input: &str) -> bool {
    let input = input.trim_start();
    ["/skill", "/coding-role"].iter().any(|&command| {
        input == command
            || input
                .strip_prefix(command)
                .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOptions {
    pub prompt: Option<String>,
    pub attachments: Vec<InputAttachmentPath>,
    pub interactive: bool,
    /// True only when stdin line input is already echoed to the diagnostics terminal.
    /// The production entry point derives this from the terminal descriptors and ECHO mode.
    pub input_echoes_to_diagnostics: bool,
    pub json: bool,
    pub interactive_approval: bool,
    pub local_config_display: Option<LocalConfigDisplay>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalConfigDisplay {
    pub config_path: PathBuf,
    pub config_source: String,
    pub workspace_root: PathBuf,
    pub loaded_model: String,
    pub(crate) loaded_settings: SessionDisplaySettings,
    pub(crate) loaded_config: crate::product::LoadedConfigSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionDisplaySettings {
    pub(crate) service_tier: Option<String>,
    pub(crate) anthropic_speed: Option<String>,
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) anthropic_thinking: Option<codepursuit_storage::AnthropicThinkingSelection>,
    pub(crate) gemini_thinking: Option<codepursuit_storage::GeminiThinkingSelection>,
    pub(crate) response_language: crate::response_language::ResponseLanguage,
}

impl LocalConfigDisplay {
    pub fn from_config(
        config_path: PathBuf,
        config_source: impl Into<String>,
        workspace_root: PathBuf,
        config: &crate::ProductConfig,
    ) -> Self {
        Self {
            config_path,
            config_source: config_source.into(),
            workspace_root,
            loaded_model: config.provider_target().model().as_str().to_owned(),
            loaded_config: config.configuration_snapshot(),
            loaded_settings: SessionDisplaySettings {
                service_tier: config.service_tier().map(|tier| tier.as_str().to_owned()),
                anthropic_speed: config
                    .anthropic_speed()
                    .map(|speed| speed.as_str().to_owned()),
                reasoning_effort: config
                    .reasoning_effort()
                    .map(|effort| effort.as_str().to_owned()),
                anthropic_thinking: config.anthropic_thinking().cloned(),
                gemini_thinking: config.gemini_thinking().cloned(),
                response_language: config.response_language(),
            },
        }
    }
}

impl SessionDisplaySettings {
    pub(crate) fn from_descriptor(
        descriptor: &codepursuit_storage::SessionDescriptor,
        response_language: crate::response_language::ResponseLanguage,
    ) -> Self {
        Self {
            service_tier: descriptor
                .service_tier()
                .map(|tier| tier.as_str().to_owned()),
            anthropic_speed: descriptor
                .anthropic_speed()
                .map(|speed| speed.as_str().to_owned()),
            reasoning_effort: descriptor.reasoning_effort().map(str::to_owned),
            anthropic_thinking: descriptor.anthropic_thinking().cloned(),
            gemini_thinking: descriptor.gemini_thinking().cloned(),
            response_language,
        }
    }
}

pub fn serve_cli<P, R>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    input: R,
    output: &mut dyn Write,
    diagnostics: &mut dyn Write,
    options: CliOptions,
) -> io::Result<RunExit>
where
    P: CancellableProviderPort,
    R: BufRead + Send + 'static,
{
    with_cli_input(input, options, |pump, options| {
        serve_cli_on_pump(
            runtime,
            provider,
            output,
            diagnostics,
            CliStart {
                options,
                configuration_adoption: false,
                invocation: CliInvocation::Run {
                    stdin_material: None,
                },
            },
            pump,
        )
        .map(|(exit, _)| exit)
    })
}

/// A resume command presents the selected session even if its next prompt
/// cannot start. A run command reports the outcome of its own input.
pub enum CliInvocation {
    Session,
    Run { stdin_material: Option<String> },
}

/// Serve a configured Product, retaining one input pump across configuration changes.
pub fn serve_configured_cli<R>(
    product: &mut crate::Product,
    input: R,
    output: &mut dyn Write,
    diagnostics: &mut dyn Write,
    options: CliOptions,
    mut invocation: CliInvocation,
    mut configuration_changed: impl FnMut(&crate::InvocationDisclosure, &LocalConfigDisplay),
) -> io::Result<RunExit>
where
    R: BufRead + Send + 'static,
{
    if matches!(
        invocation,
        CliInvocation::Run {
            stdin_material: Some(_)
        }
    ) && (options.prompt.is_none() || options.interactive)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "stdin material requires a noninteractive prompt",
        ));
    }
    with_cli_input(input, options, |pump, mut options| {
        loop {
            options.interactive_approval = product.interactive_approval();
            let (runtime, provider, _) = product.parts_mut();
            let (exit, prepared) = serve_cli_on_pump(
                runtime,
                provider,
                output,
                diagnostics,
                CliStart {
                    options: options.clone(),
                    configuration_adoption: true,
                    invocation: std::mem::replace(&mut invocation, CliInvocation::Session),
                },
                pump,
            )?;
            let Some(prepared) = prepared else {
                return Ok(exit);
            };
            let PreparedConfiguration {
                product: next,
                display,
                disclosure,
            } = prepared;
            *product = next;
            configuration_changed(&disclosure, &display);
            writeln!(
                diagnostics,
                "Configuration adopted in new Session {}.",
                terminal_text(product.parts_mut().0.projection().session_id().as_str())
            )?;
            diagnostics.flush()?;
            options.local_config_display = Some(display);
            options.prompt = None;
            options.attachments.clear();
        }
    })
}

struct CliStart {
    options: CliOptions,
    configuration_adoption: bool,
    invocation: CliInvocation,
}

fn select_stdin_material(
    runtime: &mut SessionRuntime,
    text: &str,
    attachments: &mut Vec<InputAttachmentSelection>,
) -> io::Result<()> {
    let material = match runtime
        .create_input_material(text)
        .map_err(|error| io::Error::other(format!("could not save stdin material: {error}")))?
    {
        crate::session::MaterialSaveOutcome::Saved(material) => material,
        crate::session::MaterialSaveOutcome::Pending {
            material_id,
            outcome_unknown,
            reason,
        } => {
            let status = if outcome_unknown {
                "save outcome is unknown"
            } else {
                "save failed"
            };
            return Err(io::Error::other(format!(
                "stdin material {material_id} {status}: {reason}"
            )));
        }
    };
    let end = u32::try_from(text.len()).expect("saved material fits its 8 MiB limit");
    runtime
        .select_input_material(
            &material.material_id,
            Some(crate::input::MaterialRange::Bytes { start: 0, end }),
            attachments,
        )
        .map_err(|error| {
            io::Error::other(format!(
                "stdin material {} was saved but could not be selected: {error}",
                material.material_id
            ))
        })
}

struct CliInputPump {
    sender: SyncSender<OwnerEvent<CliInput>>,
    receiver: mpsc::Receiver<OwnerEvent<CliInput>>,
    activity_tick_enabled: Arc<AtomicBool>,
    autosave_tick_enabled: Arc<AtomicBool>,
}

fn with_cli_input<R, T>(
    input: R,
    options: CliOptions,
    run: impl FnOnce(&CliInputPump, CliOptions) -> io::Result<T>,
) -> io::Result<T>
where
    R: BufRead + Send + 'static,
{
    if options
        .prompt
        .as_ref()
        .is_some_and(|prompt| prompt.len() > MAX_CONTEXT_FRAGMENT_BYTES)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "prompt exceeds the 64 KiB UTF-8 text limit; use an interactive Session and /material add to select excerpts",
        ));
    }
    if options
        .prompt
        .as_ref()
        .is_some_and(|prompt| prompt.trim().is_empty())
        || options.prompt.is_none() && !options.interactive
        || options.json && options.interactive
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "CLI options do not select an input mode",
        ));
    }
    let (sender, receiver) = mpsc::sync_channel(1);
    if let Some(prompt) = options.prompt.as_ref() {
        sender
            .send(OwnerEvent::Input(CliInput::Prompt(
                prompt.as_bytes().to_vec(),
            )))
            .map_err(|_| io::Error::other("CLI owner stopped before receiving the prompt"))?;
    }
    if options.interactive {
        let reader_sender = sender.clone();
        thread::spawn(move || read_input(input, reader_sender));
    }
    let signal_sender = sender.clone();
    let signal_pending = Arc::new(AtomicBool::new(false));
    let signal_id = flag::register(SIGINT, Arc::clone(&signal_pending))?;
    let stop_signals = Arc::new(AtomicBool::new(false));
    let activity_tick_enabled = Arc::new(AtomicBool::new(false));
    let autosave_tick_enabled = Arc::new(AtomicBool::new(false));
    let signal_stop = Arc::clone(&stop_signals);
    let signal_activity_tick_enabled = Arc::clone(&activity_tick_enabled);
    let signal_autosave_tick_enabled = Arc::clone(&autosave_tick_enabled);
    let signal_thread = thread::spawn(move || {
        let mut deliver = false;
        let mut next_activity_tick = Instant::now() + CLI_ACTIVITY_TICK;
        let mut pending_provider_tick = false;
        while !signal_stop.load(Ordering::Acquire) {
            deliver |= signal_pending.swap(false, Ordering::AcqRel);
            if deliver {
                match signal_sender.try_send(OwnerEvent::Input(CliInput::Interrupt)) {
                    Ok(()) => deliver = false,
                    Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => return,
                }
            }
            let now = Instant::now();
            if !signal_activity_tick_enabled.load(Ordering::Acquire) {
                next_activity_tick = now + CLI_ACTIVITY_TICK;
                pending_provider_tick = false;
            } else if now >= next_activity_tick {
                next_activity_tick = now + CLI_ACTIVITY_TICK;
                pending_provider_tick = true;
            }
            if pending_provider_tick || signal_autosave_tick_enabled.load(Ordering::Acquire) {
                match signal_sender.try_send(OwnerEvent::Input(CliInput::ActivityTick {
                    provider_tick: pending_provider_tick,
                })) {
                    Ok(()) => pending_provider_tick = false,
                    Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => return,
                }
            }
            thread::park_timeout(Duration::from_millis(50));
        }
    });
    let pump = CliInputPump {
        sender,
        receiver,
        activity_tick_enabled,
        autosave_tick_enabled,
    };
    let result = run(&pump, options);
    drop(pump);
    low_level::unregister(signal_id);
    stop_signals.store(true, Ordering::Release);
    signal_thread.thread().unpark();
    let stopped = signal_thread
        .join()
        .map_err(|_| io::Error::other("CLI signal handler panicked"));
    match (result, stopped) {
        (Err(error), Err(stop_error)) => Err(io::Error::other(format!("{error}; {stop_error}"))),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Ok(result), Ok(())) => Ok(result),
    }
}

fn serve_cli_on_pump<P: CancellableProviderPort>(
    runtime: &mut SessionRuntime,
    provider: &mut P,
    output: &mut dyn Write,
    diagnostics: &mut dyn Write,
    start: CliStart,
    pump: &CliInputPump,
) -> io::Result<(RunExit, Option<PreparedConfiguration>)> {
    let CliStart {
        options,
        configuration_adoption,
        invocation,
    } = start;
    let one_turn = options.prompt.is_some();
    let mut attachments = options
        .attachments
        .into_iter()
        .map(InputAttachmentSelection::whole_file)
        .collect::<Vec<_>>();
    let session_command = matches!(invocation, CliInvocation::Session);
    if let CliInvocation::Run {
        stdin_material: Some(text),
    } = invocation
        && let Err(error) = select_stdin_material(runtime, &text, &mut attachments)
    {
        if options.json {
            let failure = RunInputFailure::rejected(
                Some(runtime.projection().session_id().clone()),
                cli_problem("cli.material_save_failed", &error.to_string()),
            );
            failure.write(output)?;
        }
        return Err(error);
    }
    let view = runtime.product_view();
    let mut adapter = CliAdapter {
        models_loading: false,
        pending_model_discovery: None,
        output,
        diagnostics,
        view,
        one_turn,
        session_command,
        interactive: options.interactive,
        input_echoes_to_diagnostics: options.input_echoes_to_diagnostics,
        json: options.json,
        interactive_approval: options.interactive_approval,
        local_config_display: options.local_config_display,
        configuration_adoption,
        pending_configuration: None,
        prepared_configuration: None,
        attachments,
        pending_submission: None,
        pending_queued_start: None,
        rejected_input: None,
        last_input_failed: false,
        composer_version: 0,
        composer_autosave: ComposerAutosave::new(0),
        reservation_paused_composer_autosave: false,
        recovery_autosave: ComposerAutosave::new(0),
        shell_composer_input: None,
        recovery_edit: None,
        recovery_edit_loaded: false,
        unsubmitted: None,
        unconfirmed_unsubmitted: None,
        follow_ups: VecDeque::new(),
        queue_paused: false,
        session_drafts: HashMap::new(),
        fork_requests: None,
        input_draft_loaded: false,
        skip_input_draft_saving: false,
        exit_after_interrupt: false,
        background_interrupt_pending: false,
        waiting_for_verification: false,
        run_input_failure: None,
        exit: None,
        approval_focus: approval::ApprovalFocus::default(),
        last_prompt: None,
        last_json_revision: None,
        input_closed: false,
        last_terminal_status: None,
        last_permission_review: None,
        last_activity: None,
        reduced_motion: options.interactive && !one_turn && !options.json && reduced_motion(),
        live_attempt: None,
        commentary: None,
        live_text: String::new(),
        live_line_open: false,
        activity_tick_enabled: Arc::clone(&pump.activity_tick_enabled),
        autosave_tick_enabled: Arc::clone(&pump.autosave_tick_enabled),
        task_wait: LocalTaskWait::default(),
        provider_activity: None,
        changes_sender: pump.sender.clone(),
        changes_worker: None,
        changes_generation: 0,
        file_check_worker: None,
        file_check_pending: None,
        review_preflight_active: false,
        coding_child_prompt: None,
        coding_child_response_pending: false,
        coding_child_submitted_response: None,
        background_coding_submitted_responses: HashMap::new(),
        pending_local_shell: None,
        rendered_local_shells: HashSet::new(),
        local_shell_live_tail: None,
    };
    let result = serve_owner(
        runtime,
        provider,
        &mut adapter,
        &pump.sender,
        &pump.receiver,
    );
    adapter.cancel_changes_worker();
    drop(adapter.file_check_worker.take());
    pump.activity_tick_enabled.store(false, Ordering::Release);
    pump.autosave_tick_enabled.store(false, Ordering::Release);
    match finish_cli_owner(runtime, &mut adapter, result) {
        Ok(exit) => Ok((exit, adapter.prepared_configuration.take())),
        Err(error) => {
            if let Some(mut prepared) = adapter.prepared_configuration.take() {
                return Err(io::Error::other(format!(
                    "{error}; prepared Session {} was created but its configuration was not adopted",
                    prepared
                        .product
                        .parts_mut()
                        .0
                        .projection()
                        .session_id()
                        .as_str()
                )));
            }
            Err(error)
        }
    }
}

fn finish_cli_owner(
    runtime: &SessionRuntime,
    adapter: &mut CliAdapter<'_>,
    result: io::Result<()>,
) -> io::Result<RunExit> {
    // A rejected journal command may also end the owner with an I/O error.
    // Publish this invocation's outcome before handling that error.
    if let Some(failure) = &adapter.run_input_failure {
        failure.write(adapter.output)?;
        // A script must not receive the contents of other recovered drafts on stderr.
        return result.map(|()| adapter.exit.unwrap_or(RunExit::Failed));
    }
    if adapter.one_turn {
        // Owner shutdown can settle tasks without changing the turn revision.
        if !adapter.view.background_tasks.is_empty() {
            runtime.update_product_view(&mut adapter.view);
        }
        if adapter.last_json_revision.is_some() {
            write_cli_view(adapter.output, &adapter.view)?;
        }
    }
    if let Err(error) = result {
        if adapter.one_turn && adapter.json {
            return Err(error);
        }
        let reported: io::Result<()> = (|| {
            if let Some(candidate) = runtime.pending_input_material() {
                writeln!(
                    adapter.diagnostics,
                    "Material {} was not confirmed saved: {}",
                    terminal_text(&candidate.material_id),
                    terminal_text(&candidate.reason)
                )?;
                write_recoverable_material(&mut *adapter.diagnostics, &candidate.text)?;
            }
            let ordinary_input = adapter
                .shell_composer_input
                .as_ref()
                .unwrap_or(&adapter.rejected_input);
            if ordinary_input.is_some() || !adapter.attachments.is_empty() {
                writeln!(
                    adapter.diagnostics,
                    "Unsent input at owner cleanup (no new request was accepted):"
                )?;
                if let Some(input) = ordinary_input {
                    writeln!(adapter.diagnostics, "{}", terminal_text(input))?;
                }
                for attachment in &adapter.attachments {
                    writeln!(
                        adapter.diagnostics,
                        "  attachment: {}",
                        terminal_text(&attachment.display_label())
                    )?;
                }
            }
            write_recovered_inputs_for_unsaved_close(
                &mut *adapter.diagnostics,
                runtime,
                "Recovered input at owner cleanup (latest state not saved)",
            )?;
            if let Some(item) = &adapter.unsubmitted {
                writeln!(
                    adapter.diagnostics,
                    "Unsubmitted guidance (not saved):\n{}",
                    terminal_text(&item.input)
                )?;
            }
            Ok(())
        })();
        return Err(match reported {
            Ok(()) => error,
            Err(report_error) => io::Error::other(format!(
                "{error}; could not report unsaved input: {report_error}"
            )),
        });
    }
    if !adapter.follow_ups.is_empty() {
        let durable = adapter
            .follow_ups
            .iter()
            .filter(|submission| !submission.blocked)
            .count();
        let unknown = adapter
            .follow_ups
            .iter()
            .filter(|submission| submission.blocked)
            .count();
        writeln!(
            &mut *adapter.diagnostics,
            "Pending follow-ups: {durable} saved in the Session, 0 unsaved, {unknown} with an unconfirmed save outcome."
        )?;
        adapter.render_queue()?;
    }
    let ordinary_input = adapter
        .shell_composer_input
        .as_ref()
        .unwrap_or(&adapter.rejected_input);
    if ordinary_input.is_some() || !adapter.attachments.is_empty() {
        let save_status = if adapter.input_draft_save_enabled() {
            "saved for this Session"
        } else {
            "not saved"
        };
        writeln!(adapter.diagnostics, "Unsent input ({save_status}):")?;
        if let Some(input) = ordinary_input {
            writeln!(adapter.diagnostics, "{}", terminal_text(input))?;
        }
        if !adapter.attachments.is_empty() {
            writeln!(adapter.diagnostics, "Unsent attachments ({save_status}):")?;
            for path in &adapter.attachments {
                writeln!(
                    adapter.diagnostics,
                    "  attachment: {}",
                    terminal_text(&path.display_label())
                )?;
            }
        }
    }
    if adapter.skip_input_draft_saving {
        write_recovered_inputs_for_unsaved_close(
            adapter.diagnostics,
            runtime,
            "Recovered input (not saved this time)",
        )?;
        if let Some(item) = &adapter.unsubmitted {
            writeln!(
                adapter.diagnostics,
                "Unsubmitted guidance (not saved):\n{}",
                terminal_text(&item.input)
            )?;
        }
    }
    let exit = adapter
        .exit
        .expect("the CLI owner selects an exit status before returning");
    if adapter.one_turn && exit == RunExit::Success {
        return verification::finish(&adapter.view, adapter.diagnostics);
    }
    Ok(exit)
}

fn write_cli_view(output: &mut dyn Write, view: &ProductView) -> io::Result<()> {
    serde_json::to_writer(&mut *output, view)?;
    output.write_all(b"\n")?;
    output.flush()
}

// A JSON string is a reversible representation even for CRLF, tabs and terminal
// control characters. Escape the remaining Unicode controls for terminal display.
fn write_recoverable_material(diagnostics: &mut dyn Write, text: &str) -> io::Result<()> {
    use std::fmt::Write as _;

    let encoded = serde_json::to_string(text).map_err(io::Error::other)?;
    let mut safe = String::with_capacity(encoded.len());
    for character in encoded.chars() {
        if character.is_control() {
            write!(&mut safe, "\\u{:04x}", u32::from(character))
                .expect("writing to a String cannot fail");
        } else {
            safe.push(character);
        }
    }
    writeln!(diagnostics, "Unsaved material as a JSON string:")?;
    writeln!(diagnostics, "{safe}")
}

fn resolve_cli_material_id(runtime: &SessionRuntime, id: &str) -> Result<String, String> {
    if runtime
        .pending_input_material()
        .is_some_and(|candidate| candidate.material_id == id)
    {
        return Ok(id.to_owned());
    }
    let mut ids = runtime
        .input_materials()
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|material| material.material_id)
        .collect::<Vec<_>>();
    if let Some(pending) = runtime.pending_input_material()
        && !ids.contains(&pending.material_id)
    {
        ids.push(pending.material_id.clone());
    }
    if let Some(exact) = ids.iter().find(|candidate| candidate.as_str() == id) {
        return Ok(exact.clone());
    }
    if id.is_empty() {
        return Err("a material ID is required".to_owned());
    }
    let mut matches = ids.iter().filter(|candidate| candidate.starts_with(id));
    match (matches.next(), matches.next()) {
        (Some(material_id), None) => Ok(material_id.clone()),
        (None, _) => Err(format!("material {id} was not found")),
        _ => Err(format!("material ID {id} is ambiguous")),
    }
}

fn write_recovered_inputs_for_unsaved_close(
    diagnostics: &mut dyn Write,
    runtime: &SessionRuntime,
    label: &str,
) -> io::Result<()> {
    for item in runtime.recovered_inputs() {
        writeln!(diagnostics, "{label}: {}", terminal_text(&item.recovery_id))?;
        writeln!(diagnostics, "{}", terminal_text(&item.input))?;
        for attachment in &item.attachments {
            writeln!(
                diagnostics,
                "  attachment: {}",
                terminal_text(&attachment.display_label())
            )?;
        }
    }
    Ok(())
}

fn write_recovered_input_details(
    diagnostics: &mut dyn Write,
    item: &RecoveredInput,
    state_override: Option<&str>,
) -> io::Result<()> {
    let state = state_override.unwrap_or(match item.state {
        RecoveredInputState::Rejected => "rejected",
        RecoveredInputState::Pending => "pending",
        RecoveredInputState::Unknown => "unknown; check before sending",
    });
    writeln!(
        diagnostics,
        "Recovered {} · {state}",
        terminal_text(&item.recovery_id)
    )?;
    match &item.attempt {
        InputAttempt::StartTurn {
            command_id,
            turn_id,
        } => writeln!(
            diagnostics,
            "  original attempt: start turn · command {} · turn {}",
            terminal_text(command_id.as_str()),
            terminal_text(turn_id.as_str())
        )?,
        InputAttempt::Guidance {
            command_id,
            turn_id,
        } => writeln!(
            diagnostics,
            "  original attempt: guidance · command {} · turn {}",
            terminal_text(command_id.as_str()),
            terminal_text(turn_id.as_str())
        )?,
        InputAttempt::Enqueue { queue_id } => writeln!(
            diagnostics,
            "  original attempt: enqueue · queue {}",
            terminal_text(queue_id)
        )?,
    }
    writeln!(diagnostics, "{}", terminal_text(&item.input))?;
    for attachment in &item.attachments {
        writeln!(
            diagnostics,
            "  attachment: {}",
            terminal_text(&attachment.display_label())
        )?;
    }
    if let Some(reason) = &item.reason {
        writeln!(diagnostics, "  reason: {}", terminal_text(reason))?;
    }
    Ok(())
}

enum CliInput {
    Prompt(Vec<u8>),
    Line(Vec<u8>),
    Changes(Box<ChangesResult>),
    FileCheck(Box<FileCheckCompleted>),
    TooLarge,
    Interrupt,
    ActivityTick { provider_tick: bool },
    End,
}

pub(crate) struct FileCheckJob {
    pub(crate) generation: u64,
    pub(crate) session_id: SessionId,
    pub(crate) check: RecordedVerification,
    pub(crate) database_path: PathBuf,
    pub(crate) roots: Vec<Arc<codepursuit_platform::ManagedWorkspace>>,
}

pub(crate) struct FileCheckCompleted {
    pub(crate) generation: u64,
    pub(crate) session_id: SessionId,
    pub(crate) check: RecordedVerification,
    pub(crate) result: Result<crate::VerificationFileComparison, String>,
}

pub(crate) struct FileCheckWorker {
    pub(crate) generation: u64,
    cancellation: ProcessCancellation,
    stopping: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FileCheckWorker {
    pub(crate) fn cancel(&self) {
        self.cancellation.cancel();
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.thread
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
    }

    #[cfg(test)]
    pub(crate) fn from_test_thread(
        generation: u64,
        cancellation: ProcessCancellation,
        stopping: Arc<AtomicBool>,
        thread: thread::JoinHandle<()>,
    ) -> Self {
        Self {
            generation,
            cancellation,
            stopping,
            thread: Some(thread),
        }
    }
}

impl Drop for FileCheckWorker {
    fn drop(&mut self) {
        self.cancel();
        self.stopping.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

pub(crate) fn spawn_file_check<I: Send + 'static>(
    job: FileCheckJob,
    sender: SyncSender<OwnerEvent<I>>,
    event: fn(FileCheckCompleted) -> I,
) -> FileCheckWorker {
    let generation = job.generation;
    let cancellation = ProcessCancellation::default();
    let worker_cancellation = cancellation.clone();
    let stopping = Arc::new(AtomicBool::new(false));
    let worker_stopping = Arc::clone(&stopping);
    let thread = thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            compare_file_check_from_roots(
                &job.check,
                &job.database_path,
                &job.session_id,
                &job.roots,
                &worker_cancellation,
            )
        }))
        .unwrap_or_else(|_| Err("verification file comparison worker panicked".to_owned()));
        let completion = FileCheckCompleted {
            generation: job.generation,
            session_id: job.session_id,
            check: job.check,
            result,
        };
        let mut message = OwnerEvent::Input(event(completion));
        while !worker_stopping.load(Ordering::Acquire) {
            match sender.try_send(message) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => return,
                Err(TrySendError::Full(returned)) => {
                    message = returned;
                    thread::park_timeout(Duration::from_millis(10));
                }
            }
        }
    });
    FileCheckWorker {
        generation,
        cancellation,
        stopping,
        thread: Some(thread),
    }
}

struct ChangesResult {
    generation: u64,
    session_id: SessionId,
    path: Option<String>,
    result: io::Result<(ChangeListing, Option<ChangePatch>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptKind {
    User,
    Approval,
    Answer,
    RecoveryEdit,
    UnsubmittedGuidance,
}

struct PendingCliSubmission {
    turn_id: TurnId,
    command_id: CommandId,
    compaction_dispatched: Option<bool>,
    settled: bool,
    suppress_user_body_render: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueItemOperation {
    Recall,
    Delete,
    First,
}

#[derive(Default)]
struct CliSessionDraft {
    rejected_input: Option<String>,
    attachments: Vec<InputAttachmentSelection>,
    composer_version: u64,
    input_draft_loaded: bool,
}

struct CliAdapter<'a> {
    models_loading: bool,
    pending_model_discovery: Option<crate::model_settings::DiscoveryMenu>,
    output: &'a mut dyn Write,
    diagnostics: &'a mut dyn Write,
    view: ProductView,
    one_turn: bool,
    session_command: bool,
    interactive: bool,
    input_echoes_to_diagnostics: bool,
    json: bool,
    interactive_approval: bool,
    local_config_display: Option<LocalConfigDisplay>,
    configuration_adoption: bool,
    pending_configuration: Option<ConfigurationCandidate>,
    prepared_configuration: Option<PreparedConfiguration>,
    attachments: Vec<InputAttachmentSelection>,
    pending_submission: Option<PendingCliSubmission>,
    pending_queued_start: Option<String>,
    rejected_input: Option<String>,
    last_input_failed: bool,
    composer_version: u64,
    composer_autosave: ComposerAutosave,
    reservation_paused_composer_autosave: bool,
    recovery_autosave: ComposerAutosave,
    // Shell submissions temporarily reuse rejected_input. Keep the ordinary
    // body for the autosave projection while that separate role is active.
    shell_composer_input: Option<Option<String>>,
    recovery_edit: Option<RecoveryEditSnapshot>,
    recovery_edit_loaded: bool,
    unsubmitted: Option<RecoveredInput>,
    // The editable guidance candidate can change while its reservation is
    // unconfirmed. Only the version submitted to Session may be released.
    unconfirmed_unsubmitted: Option<(String, u64)>,
    follow_ups: VecDeque<QueuedInput>,
    queue_paused: bool,
    session_drafts: HashMap<SessionId, CliSessionDraft>,
    fork_requests: Option<Vec<SessionForkRequest>>,
    input_draft_loaded: bool,
    skip_input_draft_saving: bool,
    exit_after_interrupt: bool,
    background_interrupt_pending: bool,
    waiting_for_verification: bool,
    run_input_failure: Option<RunInputFailure>,
    exit: Option<RunExit>,
    approval_focus: approval::ApprovalFocus,
    last_prompt: Option<(codepursuit_protocol::Revision, PromptKind)>,
    last_json_revision: Option<codepursuit_protocol::Revision>,
    input_closed: bool,
    last_terminal_status: Option<codepursuit_protocol::Revision>,
    last_permission_review: Option<(String, crate::PermissionReviewStatusView)>,
    last_activity: Option<&'static str>,
    reduced_motion: bool,
    live_attempt: Option<ModelAttemptId>,
    commentary: Option<(
        ModelAttemptId,
        HashSet<codepursuit_protocol::AssistantItemId>,
    )>,
    live_text: String,
    live_line_open: bool,
    activity_tick_enabled: Arc<AtomicBool>,
    autosave_tick_enabled: Arc<AtomicBool>,
    task_wait: LocalTaskWait,
    provider_activity: Option<CliProviderActivity>,
    changes_sender: SyncSender<OwnerEvent<CliInput>>,
    changes_worker: Option<ProcessCancellation>,
    changes_generation: u64,
    file_check_worker: Option<FileCheckWorker>,
    file_check_pending: Option<FileCheckJob>,
    review_preflight_active: bool,
    coding_child_prompt: Option<CodingChildPrompt>,
    coding_child_response_pending: bool,
    coding_child_submitted_response: Option<CodingChildResponse>,
    background_coding_submitted_responses: HashMap<String, CodingChildResponse>,
    pending_local_shell: Option<(u64, String, usize)>,
    rendered_local_shells: HashSet<TurnId>,
    local_shell_live_tail: Option<(TurnId, String, String, usize, usize)>,
}

struct CliProviderActivity {
    attempt_id: ModelAttemptId,
    started_at: Instant,
    last_byte_growth_at: Option<Instant>,
    response_bytes: u64,
    last_reported_at: Option<Instant>,
}

impl CliProviderActivity {
    fn new(attempt_id: ModelAttemptId, started_at: Instant) -> Self {
        Self {
            attempt_id,
            started_at,
            last_byte_growth_at: None,
            response_bytes: 0,
            last_reported_at: None,
        }
    }

    fn quiet_since(&self) -> Instant {
        self.last_byte_growth_at.unwrap_or(self.started_at)
    }

    fn should_report_at(&self, now: Instant) -> bool {
        if now.saturating_duration_since(self.started_at) < CLI_ACTIVITY_REPORT_AFTER {
            return false;
        }
        self.last_reported_at.is_none_or(|last_reported| {
            now.saturating_duration_since(last_reported) >= CLI_ACTIVITY_REPORT_AFTER
        })
    }

    fn observe_bytes(&mut self, response_bytes: u64, now: Instant) {
        if response_bytes > self.response_bytes {
            self.response_bytes = response_bytes;
            self.last_byte_growth_at = Some(now);
        }
    }

    fn mark_reported(&mut self, now: Instant) {
        self.last_reported_at = Some(now);
    }
}

impl OwnerAdapter for CliAdapter<'_> {
    type Input = CliInput;
    type Metadata = ();

    fn prepare_configuration_change(
        &mut self,
        runtime: &SessionRuntime,
    ) -> io::Result<OwnerControl> {
        let Some(candidate) = self.pending_configuration.take() else {
            writeln!(self.diagnostics, "Run /config preview before /config new.")?;
            self.diagnostics.flush()?;
            return Ok(OwnerControl::Continue);
        };
        writeln!(
            self.diagnostics,
            "Preparing a new Session from the configuration preview…"
        )?;
        self.diagnostics.flush()?;
        let cancellation = ProcessCancellation::default();
        let mut progress_error = None;
        let result = candidate.prepare(runtime, cancellation.clone(), |name| {
            if progress_error.is_none()
                && let Err(error) = writeln!(self.diagnostics, "Loading {}…", terminal_text(name))
                    .and_then(|()| self.diagnostics.flush())
            {
                cancellation.cancel();
                progress_error = Some(error);
            }
        });
        match (result, progress_error) {
            (Ok(mut prepared), Some(error)) => Err(io::Error::other(format!(
                "{error}; prepared Session {} was created but its configuration was not adopted",
                prepared
                    .product
                    .parts_mut()
                    .0
                    .projection()
                    .session_id()
                    .as_str()
            ))),
            (Err(error), Some(progress_error)) => {
                Err(io::Error::other(format!("{error}; {progress_error}")))
            }
            (Ok(prepared), None) => {
                self.prepared_configuration = Some(prepared);
                self.exit = Some(RunExit::Success);
                Ok(OwnerControl::Exit)
            }
            (Err(error), None) => {
                writeln!(
                    self.diagnostics,
                    "Configuration preparation failed: {}: {}. Current Session {} remains open; use /config preview to try again.",
                    error.code(),
                    terminal_text(&error.to_string()),
                    terminal_text(runtime.projection().session_id().as_str())
                )?;
                self.diagnostics.flush()?;
                Ok(OwnerControl::Continue)
            }
        }
    }

    fn supports_coding_child_interactions(&self) -> bool {
        self.interactive && !self.json && !self.input_closed
    }

    fn coding_child_prompt_changed(
        &mut self,
        runtime: &SessionRuntime,
        update: CodingChildPromptUpdate,
    ) -> io::Result<()> {
        match update {
            CodingChildPromptUpdate::Changed(prompt) => {
                let prompt = prompt.map(|prompt| *prompt);
                if let Some(prompt) = prompt.as_ref()
                    && &prompt.binding.parent.parent_session_id != runtime.projection().session_id()
                {
                    self.approval_focus.clear();
                    self.report_unconfirmed_coding_child_response()?;
                    self.coding_child_prompt = None;
                    self.coding_child_response_pending = false;
                    self.last_prompt = None;
                    writeln!(
                        self.diagnostics,
                        "The coding-child prompt no longer belongs to this Session. Wait for the current prompt before replying."
                    )?;
                } else if self.coding_child_prompt != prompt || self.coding_child_response_pending {
                    self.approval_focus.clear();
                    self.report_unconfirmed_coding_child_response()?;
                    self.coding_child_prompt = prompt;
                    self.coding_child_response_pending = false;
                    self.last_prompt = None;
                    if let Some(prompt) = self.coding_child_prompt.as_ref().cloned() {
                        if self.recovery_edit.is_some() || self.unsubmitted.is_some() {
                            writeln!(
                                self.diagnostics,
                                "Coding-child approval is waiting; save or cancel the current edit to respond."
                            )?;
                        } else {
                            self.render_coding_child_prompt(&prompt)?;
                        }
                    }
                }
            }
            CodingChildPromptUpdate::ResponseAccepted(response) => {
                if self.coding_child_submitted_response.as_ref() == Some(response.as_ref()) {
                    self.coding_child_submitted_response = None;
                    writeln!(self.diagnostics, "Child task response saved.")?;
                } else if self.coding_child_submitted_response.is_some() {
                    writeln!(
                        self.diagnostics,
                        "A different response was saved. Review the approval before replying."
                    )?;
                }
            }
            CodingChildPromptUpdate::ResponseRejected(_)
            | CodingChildPromptUpdate::StaleResponse => {
                self.approval_focus.clear();
                self.coding_child_response_pending = false;
                let was_submitted = self.report_unconfirmed_coding_child_response()?;
                self.last_prompt = None;
                if !was_submitted {
                    writeln!(
                        self.diagnostics,
                        "The previous response could not be used. Review the approval before replying."
                    )?;
                }
                if let Some(prompt) = self.coding_child_prompt.as_ref().cloned() {
                    if self.recovery_edit.is_some() || self.unsubmitted.is_some() {
                        writeln!(
                            self.diagnostics,
                            "Coding-child approval is waiting; save or cancel the current edit to respond."
                        )?;
                    } else {
                        self.render_coding_child_prompt(&prompt)?;
                    }
                }
            }
        }
        self.diagnostics.flush()
    }

    fn background_coding_response_task(&self, response: &CodingChildResponse) -> Option<String> {
        self.background_coding_submitted_responses
            .iter()
            .find_map(|(task_id, submitted)| (submitted == response).then(|| task_id.clone()))
    }

    fn background_coding_prompt_changed(
        &mut self,
        _runtime: &SessionRuntime,
        task_id: &str,
        update: CodingChildPromptUpdate,
    ) -> io::Result<()> {
        self.approval_focus.invalidate_task(task_id);
        match update {
            CodingChildPromptUpdate::Changed(Some(prompt)) => {
                if self
                    .background_coding_submitted_responses
                    .get(task_id)
                    .is_some_and(|response| response.binding != prompt.binding)
                {
                    self.background_coding_submitted_responses.remove(task_id);
                    writeln!(
                        self.diagnostics,
                        "The previous response for {} was not confirmed.",
                        terminal_text(task_id)
                    )?;
                }
                writeln!(
                    self.diagnostics,
                    "Background coding task {} needs approval",
                    terminal_text(task_id)
                )?;
                approval::write_child_details(self.diagnostics, &prompt)?;
                writeln!(
                    self.diagnostics,
                    "Use /tasks approve {} to review this request.",
                    terminal_text(task_id)
                )?;
                self.last_prompt = None;
            }
            CodingChildPromptUpdate::Changed(None) => {}
            CodingChildPromptUpdate::ResponseAccepted(response) => {
                if self.background_coding_submitted_responses.get(task_id)
                    == Some(response.as_ref())
                {
                    self.background_coding_submitted_responses.remove(task_id);
                    writeln!(
                        self.diagnostics,
                        "Background task {} response saved.",
                        terminal_text(task_id)
                    )?;
                }
            }
            CodingChildPromptUpdate::ResponseRejected(response) => {
                if self.background_coding_submitted_responses.get(task_id)
                    == Some(response.as_ref())
                {
                    self.background_coding_submitted_responses.remove(task_id);
                    writeln!(
                        self.diagnostics,
                        "Background task {} response was not accepted; review its current approval.",
                        terminal_text(task_id)
                    )?;
                }
            }
            CodingChildPromptUpdate::StaleResponse => {}
        }
        self.diagnostics.flush()
    }

    fn permission_mode_changed(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        let mode = runtime.permission_mode();
        self.interactive_approval = matches!(
            mode,
            crate::SessionApproval::Interactive
                | crate::SessionApproval::Ask
                | crate::SessionApproval::Auto
        );
        self.view = runtime.product_view();
        writeln!(
            self.diagnostics,
            "Permission mode changed for this CLI session: {} ({})",
            cli_permission_mode_name(mode),
            cli_permission_mode_scope(mode)
        )?;
        self.diagnostics.flush()?;
        self.initial_state(runtime)
    }

    fn permission_rules_changed(
        &mut self,
        runtime: &SessionRuntime,
        notice: Option<&str>,
    ) -> io::Result<OwnerControl> {
        self.view = runtime.product_view();
        if let Some(notice) = notice {
            writeln!(self.diagnostics, "{}", terminal_text(notice))?;
            writeln!(
                self.diagnostics,
                "Already approved or in-flight calls continue; the next unapproved matching call is checked again."
            )?;
        } else {
            let rules = runtime.permission_rules();
            if rules.is_empty() {
                writeln!(
                    self.diagnostics,
                    "No active exact-call permission rules in this Session."
                )?;
            } else {
                writeln!(
                    self.diagnostics,
                    "Active exact-call permission rules (cleared when this Session closes):"
                )?;
                for rule in &rules {
                    write_permission_rule(&mut *self.diagnostics, rule)?;
                }
            }
        }
        self.diagnostics.flush()?;
        self.finish_or_prompt(runtime)
    }

    fn session_name_notice(
        &mut self,
        runtime: &SessionRuntime,
        notice: &str,
    ) -> io::Result<OwnerControl> {
        writeln!(self.diagnostics, "{}", terminal_text(notice))?;
        self.diagnostics.flush()?;
        self.finish_or_prompt(runtime)
    }

    fn collaboration_mode_changed(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        self.view = runtime.product_view();
        self.queue_paused = !self.follow_ups.is_empty();
        writeln!(
            self.diagnostics,
            "Collaboration mode changed for this CLI session: {}{}",
            cli_collaboration_mode_name(runtime.collaboration_mode()),
            if runtime.collaboration_mode() == codepursuit_storage::SessionCollaborationMode::Build
            {
                "; send an implementation request to begin"
            } else {
                "; use /plan off to return to Build"
            }
        )?;
        if !self.follow_ups.is_empty() {
            writeln!(self.diagnostics, "Queued follow-ups remain paused.")?;
        }
        self.diagnostics.flush()?;
        self.finish_or_prompt(runtime)
    }

    fn checkpoint_created(
        &mut self,
        runtime: &SessionRuntime,
        checkpoint: &Checkpoint,
    ) -> io::Result<OwnerControl> {
        writeln!(
            self.diagnostics,
            "Checkpoint saved: {} (Session {} revision {})",
            terminal_text(checkpoint.checkpoint_id().as_str()),
            terminal_text(checkpoint.session_id().as_str()),
            checkpoint.revision().0
        )?;
        self.diagnostics.flush()?;
        self.initial_state(runtime)
    }

    fn rewind_previewed(
        &mut self,
        _runtime: &SessionRuntime,
        plan: &RewindPlan,
    ) -> io::Result<OwnerControl> {
        writeln!(self.diagnostics, "Rewind preview (dry-run only):")?;
        for line in plan.display_lines() {
            writeln!(self.diagnostics, "  {}", terminal_text(&line))?;
        }
        if plan.can_apply() {
            writeln!(
                self.diagnostics,
                "Review complete; pass /rewind --apply to apply this exact preview."
            )?;
        } else {
            writeln!(
                self.diagnostics,
                "Blocked: {} conflict(s); resolve them and preview again. No child was created.",
                plan.blockers().len()
            )?;
        }
        self.diagnostics.flush()?;
        Ok(OwnerControl::Continue)
    }

    fn rewind_applied(
        &mut self,
        _runtime: &SessionRuntime,
        plan: &RewindPlan,
        outcome: &RewindOutcome,
    ) -> io::Result<OwnerControl> {
        writeln!(
            self.diagnostics,
            "Rewind child Session: {}",
            terminal_text(outcome.child_session_id().as_str())
        )?;
        writeln!(
            self.diagnostics,
            "State: {} · managed coverage: {} · managed paths processed: {}",
            rewind_state_label(outcome.state()),
            rewind_coverage_label(outcome.coverage()),
            outcome.managed_paths()
        )?;
        if !plan.limitations().is_empty() {
            writeln!(
                self.diagnostics,
                "Limitations remain: {} unmanaged/external/unknown effect(s); inspect the child before relying on coverage.",
                plan.limitations().len()
            )?;
        }
        self.diagnostics.flush()?;
        self.initial_state(_runtime)
    }

    fn review_preflight_started(
        &mut self,
        runtime: &SessionRuntime,
        request: &DirectReviewRequest,
    ) -> io::Result<()> {
        self.review_preflight_active = true;
        match &request.selection {
            crate::review::ReviewSelection::New(selection) => {
                let target = runtime.current_descriptor().provider_target();
                let primary_workspace = runtime.workspace_handle();
                let workspace_id = selection
                    .workspace_id
                    .as_ref()
                    .unwrap_or(primary_workspace.binding().workspace_id());
                writeln!(
                    self.diagnostics,
                    "Preparing direct read-only review for Workspace {} with Provider {} / model {}. The child may make up to 8 additional model requests and may incur charges; /interrupt cancels before dispatch.",
                    terminal_text(workspace_id.as_str()),
                    terminal_text(target.provider_kind().as_str()),
                    terminal_text(target.model().as_str()),
                )?;
                writeln!(
                    self.diagnostics,
                    "{}",
                    crate::review::coverage_display::read_scope(
                        primary_workspace.binding().workspace_id(),
                        workspace_id
                    )
                )?;
            }
            crate::review::ReviewSelection::Continue {
                child_session_id, ..
            } => {
                writeln!(
                    self.diagnostics,
                    "Preparing to continue direct review child {}. Each invocation permits up to 8 model requests and 120 seconds and may incur charges; /interrupt cancels before dispatch.",
                    terminal_text(child_session_id.as_str()),
                )?;
            }
            crate::review::ReviewSelection::Recheck {
                child_session_id, ..
            } => {
                writeln!(
                    self.diagnostics,
                    "Preparing to recheck local review child {}. Each invocation permits up to 8 model requests and 120 seconds and may incur charges; /interrupt cancels before dispatch.",
                    terminal_text(child_session_id.as_str()),
                )?;
            }
            crate::review::ReviewSelection::Status { child_session_id } => {
                writeln!(
                    self.diagnostics,
                    "Checking saved branch review child {} locally; /interrupt cancels.",
                    terminal_text(child_session_id.as_str()),
                )?;
            }
        }
        self.diagnostics.flush()
    }

    fn review_branch_status(
        &mut self,
        _runtime: &SessionRuntime,
        status: &crate::review::BranchReviewStatus,
    ) -> io::Result<()> {
        self.review_preflight_active = false;
        if self.one_turn {
            self.exit = Some(if status.available {
                RunExit::Success
            } else {
                RunExit::Failed
            });
        }
        for line in &status.lines {
            writeln!(self.diagnostics, "{line}")?;
        }
        self.diagnostics.flush()
    }

    fn review_preflight_cancelled(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
        self.review_preflight_active = false;
        if self.one_turn {
            self.exit = Some(RunExit::Interrupted);
        }
        writeln!(
            self.diagnostics,
            "Direct review preflight cancelled; no review was dispatched."
        )?;
        self.diagnostics.flush()
    }

    fn review_finished_without_child(
        &mut self,
        runtime: &SessionRuntime,
    ) -> io::Result<OwnerControl> {
        self.review_preflight_active = false;
        if self.one_turn {
            self.exit.get_or_insert(RunExit::Failed);
        }
        if self.exit.is_some() {
            return Ok(OwnerControl::Exit);
        }
        self.finish_or_prompt(runtime)
    }

    fn review_empty(
        &mut self,
        _runtime: &SessionRuntime,
        prepared: &crate::review::PreparedReview,
    ) -> io::Result<()> {
        self.review_preflight_active = false;
        if self.one_turn {
            self.exit = Some(RunExit::Success);
        }
        writeln!(
            self.diagnostics,
            "No selected changes for direct review (workspace={} · scope={}); no child was started.",
            terminal_text(prepared.workspace_id.as_str()),
            terminal_text(&prepared.target),
        )?;
        self.diagnostics.flush()
    }

    fn review_started(
        &mut self,
        _runtime: &SessionRuntime,
        review: &codepursuit_protocol::ReviewStartedPayload,
    ) -> io::Result<()> {
        self.review_preflight_active = false;
        let target = crate::view::review_pinned_summary(
            review.branch.as_ref(),
            review.resolved_head.as_deref(),
            review.resolved_base.as_deref(),
        )
        .unwrap_or_else(|| review.target.clone());
        writeln!(
            self.diagnostics,
            "Direct review started: workspace={} · scope={} · paths={} · child={} · Provider/model={}/{}",
            terminal_text(review.workspace_id.as_str()),
            terminal_text(&target),
            review.selected_paths.len(),
            terminal_text(review.child_session_id.as_str()),
            terminal_text(&review.provider),
            terminal_text(&review.model),
        )?;
        self.diagnostics.flush()
    }

    fn review_output(&mut self, _output: ProcessOutputChunk) -> io::Result<()> {
        self.activity("review")
    }

    fn review_completed(
        &mut self,
        runtime: &SessionRuntime,
        review: &codepursuit_protocol::ReviewOutcomeCommittedPayload,
    ) -> io::Result<()> {
        let started = runtime.current_review().map(|state| state.started());
        let child = started.map_or("unknown", |state| state.child_session_id.as_str());
        let workspace_id = started.map_or("unknown", |state| state.workspace_id.as_str());
        let metrics = crate::review::outcome_metrics(review.result.as_ref());
        writeln!(
            self.diagnostics,
            "Direct review {:?}: workspace={} · child={} · requests={} · usage={}",
            review.outcome,
            terminal_text(workspace_id),
            terminal_text(child),
            metrics.0,
            metrics.1,
        )?;
        self.diagnostics.flush()
    }

    fn model_changed(
        &mut self,
        runtime: &SessionRuntime,
        effort_cleared: bool,
        thinking_cleared: bool,
    ) -> io::Result<OwnerControl> {
        writeln!(
            self.diagnostics,
            "Model settings saved: {}{}",
            terminal_text(&crate::model_settings::summary(runtime)),
            match (effort_cleared, thinking_cleared) {
                (true, true) =>
                    "; previous native effort was cleared because support for the selected model is unconfirmed; previous native thinking selection was cleared when changing models, so reselect it for this model if needed",
                (true, false) =>
                    "; previous native effort was cleared because support for the selected model is unconfirmed",
                (false, true) =>
                    "; previous native thinking selection was cleared when changing models, so reselect it for this model if needed",
                (false, false) => "",
            },
        )?;
        self.diagnostics.flush()?;
        self.finish_or_prompt(runtime)
    }

    fn language_changed(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        let language = runtime
            .response_language()
            .map_err(|error| io::Error::other(error.to_string()))?;
        writeln!(
            self.diagnostics,
            "{} {} ({})",
            ui_text("Reply language:", "回复语言已设为"),
            language.label(),
            language.as_str()
        )?;
        self.diagnostics.flush()?;
        self.finish_or_prompt(runtime)
    }

    fn models_loaded(
        &mut self,
        runtime: &SessionRuntime,
        models: Vec<codepursuit_providers::AvailableModel>,
    ) -> io::Result<OwnerControl> {
        if let Some(menu) = self.pending_model_discovery.take() {
            let text = match menu {
                crate::model_settings::DiscoveryMenu::Effort => {
                    crate::model_settings::effort_menu(runtime)
                }
                crate::model_settings::DiscoveryMenu::Thinking => {
                    crate::model_settings::thinking_menu(runtime)
                }
            };
            writeln!(self.diagnostics, "{}", terminal_text(&text))?;
            self.diagnostics.flush()?;
            return Ok(OwnerControl::Continue);
        }
        writeln!(
            self.diagnostics,
            "Available models from this API (reported limits are tokens; selecting one applies its exact observation to this Session):"
        )?;
        let anthropic_messages = crate::model_settings::anthropic_messages_target(
            runtime.current_descriptor().provider_target(),
        );
        for model in &models {
            let selected = model.id
                == runtime
                    .current_descriptor()
                    .provider_target()
                    .model()
                    .as_str();
            writeln!(
                self.diagnostics,
                "{} {}{}  · limits: {}{}",
                if selected { "*" } else { " " },
                terminal_text(&model.id),
                model
                    .name
                    .as_deref()
                    .map(|name| format!("  {}", terminal_text(name)))
                    .unwrap_or_default(),
                crate::model_settings::reported_model_limits(model),
                if anthropic_messages {
                    format!(
                        " · Model images: {}",
                        crate::model_settings::image_input_support_label(
                            model.anthropic_image_input_supported
                        )
                    )
                } else {
                    String::new()
                }
            )?;
        }
        if models.is_empty() {
            writeln!(self.diagnostics, "The API returned no models.")?;
        }
        writeln!(self.diagnostics, "Use /model MODEL_ID to select a model.")?;
        self.diagnostics.flush()?;
        Ok(OwnerControl::Continue)
    }

    fn models_loading(&mut self) -> io::Result<()> {
        self.models_loading = true;
        writeln!(
            self.diagnostics,
            "Fetching models from this API… /interrupt cancels."
        )?;
        self.diagnostics.flush()
    }

    fn models_finished(&mut self) -> io::Result<()> {
        self.models_loading = false;
        Ok(())
    }

    fn models_aborted(&mut self, _runtime: &SessionRuntime, _cancelled: bool) -> io::Result<()> {
        self.pending_model_discovery = None;
        Ok(())
    }

    fn session_changed(
        &mut self,
        runtime: &SessionRuntime,
        fork_source: Option<&SessionForkSource>,
    ) -> io::Result<OwnerControl> {
        self.task_wait.clear();
        self.approval_focus.clear();
        self.background_coding_submitted_responses.clear();
        let rejected_input = self.rejected_input.take();
        let ordinary_input = self.shell_composer_input.take().unwrap_or(rejected_input);
        let input_draft_loaded =
            self.input_draft_loaded || ordinary_input.is_some() || !self.attachments.is_empty();
        self.session_drafts.insert(
            self.view.session_id.clone(),
            CliSessionDraft {
                rejected_input: ordinary_input,
                attachments: std::mem::take(&mut self.attachments),
                composer_version: self.composer_version,
                input_draft_loaded,
            },
        );
        let in_process_draft = self
            .session_drafts
            .remove(runtime.projection().session_id());
        let draft = in_process_draft.unwrap_or_default();
        self.attachments = draft.attachments;
        self.rejected_input = draft.rejected_input;
        self.composer_version = draft.composer_version;
        self.recovery_edit = None;
        self.recovery_edit_loaded = false;
        self.recovery_autosave.reset(0);
        self.unsubmitted = None;
        self.unconfirmed_unsubmitted = None;
        self.shell_composer_input = None;
        self.input_draft_loaded = draft.input_draft_loaded;
        self.reset_composer_autosave();
        self.reservation_paused_composer_autosave = false;
        self.fork_requests = None;
        // The reopened journal is authoritative, including a reorder whose
        // acknowledgement did not reach this client.
        self.follow_ups.clear();
        self.queue_paused = true;
        self.sync_durable_queue(runtime)?;
        self.queue_paused = !self.follow_ups.is_empty();
        self.cancel_changes_worker();
        self.view = runtime.product_view();
        self.pending_submission = None;
        self.pending_queued_start = None;
        self.last_input_failed = false;
        self.pending_local_shell = None;
        self.rendered_local_shells.clear();
        self.local_shell_live_tail = None;
        self.last_prompt = None;
        self.last_json_revision = None;
        self.last_terminal_status = None;
        self.last_activity = None;
        self.clear_provider_activity();
        self.live_attempt = None;
        self.live_text.clear();
        self.live_line_open = false;
        self.exit_after_interrupt = false;
        self.review_preflight_active = false;
        if fork_source.is_none() {
            writeln!(
                self.diagnostics,
                "Session: {}",
                terminal_text(self.view.session_id.as_str())
            )?;
            self.diagnostics.flush()?;
        }
        self.present_initial_state(runtime, fork_source)
    }

    fn recovered_initial_state(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        if self.is_json_run() {
            return Ok(self.reject_blocked_run());
        }
        self.restore_input_draft(runtime)?;
        self.state_changed(runtime, runtime.cursor())
    }

    fn initial_state(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        runtime.update_product_view(&mut self.view);
        self.sync_permission_review_notice()?;
        self.present_initial_state(runtime, None)
    }

    fn save_input_draft(
        &mut self,
        runtime: &mut SessionRuntime,
    ) -> Result<(), crate::session::SessionRuntimeError> {
        if let Some(snapshot) = self.input_snapshot() {
            runtime.save_interactive_input_snapshot(&snapshot)?;
            self.input_draft_loaded = true;
            self.unsubmitted = None;
            if let Some(edit) = &mut self.recovery_edit {
                edit.base_version = runtime.resolve_recovered_input(&edit.recovery_id)?.version;
            }
        } else if !self.input_draft_loaded
            && (self.unsubmitted.is_some() || self.recovery_edit.is_some())
        {
            return Err(codepursuit_storage::SqliteJournalError::InputVersionConflict {
                detail: "The current edit cannot be saved because the original composer could not be restored. The edit remains open.".to_owned(),
            }
            .into());
        }
        Ok(())
    }

    fn input_snapshot(&self) -> Option<InteractiveInputSnapshot> {
        if !self.interactive || self.one_turn || !self.input_draft_loaded {
            return None;
        }
        Some(InteractiveInputSnapshot {
            composer: self.composer_autosave_snapshot(self.composer_version),
            recovery_edit: self.recovery_edit.clone(),
            unsubmitted: self.unsubmitted.clone(),
        })
    }

    fn input_snapshot_saved(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        if self.interactive && !self.one_turn && self.input_draft_loaded {
            self.unsubmitted = None;
        }
        if let Some(edit) = &mut self.recovery_edit {
            edit.base_version = runtime
                .resolve_recovered_input(&edit.recovery_id)
                .map_err(|error| io::Error::other(error.to_string()))?
                .version;
            self.recovery_autosave.reset(edit.edit_version);
        }
        self.reset_composer_autosave();
        Ok(())
    }

    fn can_retry_input_draft_save(&self) -> bool {
        self.interactive && !self.json && !self.input_closed
    }

    fn input_draft_save_enabled(&self) -> bool {
        self.interactive && !self.one_turn && !self.skip_input_draft_saving
    }

    fn skip_input_draft_save(&mut self) {
        self.skip_input_draft_saving = true;
        self.sync_autosave_tick();
    }

    fn resume_after_input_draft_save_failure(
        &mut self,
        runtime: &SessionRuntime,
    ) -> io::Result<OwnerControl> {
        self.exit = None;
        self.exit_after_interrupt = false;
        self.view = runtime.product_view();
        self.prompt(runtime)?;
        Ok(OwnerControl::Continue)
    }

    fn input_closed(&mut self, _runtime: &SessionRuntime) -> io::Result<()> {
        self.approval_focus.clear();
        self.input_closed = true;
        self.task_wait.clear();
        self.sync_autosave_tick();
        if self.coding_child_prompt.take().is_some() {
            self.coding_child_response_pending = false;
            self.last_prompt = None;
        }
        self.cancel_changes_worker();
        Ok(())
    }

    fn action(
        &mut self,
        input: Self::Input,
        runtime: &mut SessionRuntime,
    ) -> io::Result<OwnerAction<Self::Metadata>> {
        let action = match input {
            CliInput::End => {
                let child_prompt_waiting = self.coding_child_prompt.is_some();
                self.input_closed(runtime)?;
                if child_prompt_waiting {
                    self.interrupt(runtime, true)?
                } else if matches!(self.finish_or_prompt(runtime)?, OwnerControl::Exit) {
                    OwnerAction::Exit
                } else {
                    OwnerAction::Ignore
                }
            }
            CliInput::Prompt(prompt) => self.semantic_input(
                runtime,
                String::from_utf8(prompt).expect("a command-line prompt is valid UTF-8"),
                false,
            )?,
            CliInput::Line(_) | CliInput::TooLarge if self.waiting_for_verification => {
                writeln!(
                    self.diagnostics,
                    "Input was not sent. Waiting for verification. Press Ctrl+C to cancel."
                )?;
                self.diagnostics.flush()?;
                OwnerAction::Ignore
            }
            CliInput::TooLarge => {
                self.last_prompt = None;
                self.problem(
                    runtime,
                    &cli_problem("cli.input_too_large", "input line exceeds 8 MiB"),
                )?;
                if matches!(self.finish_or_prompt(runtime)?, OwnerControl::Exit) {
                    OwnerAction::Exit
                } else {
                    OwnerAction::Ignore
                }
            }
            CliInput::Interrupt => self.interrupt(runtime, true)?,
            CliInput::ActivityTick { provider_tick } => {
                if provider_tick {
                    self.activity_tick(Instant::now())?;
                }
                OwnerAction::Ignore
            }
            CliInput::Changes(result) => {
                let action = self.changes_result(runtime, *result)?;
                if matches!(&action, OwnerAction::Ignore)
                    && matches!(self.finish_or_prompt(runtime)?, OwnerControl::Exit)
                {
                    OwnerAction::Exit
                } else {
                    action
                }
            }
            CliInput::FileCheck(result) => {
                let result = *result;
                if self
                    .file_check_worker
                    .as_ref()
                    .is_some_and(|worker| worker.generation == result.generation)
                {
                    drop(self.file_check_worker.take());
                    if let Some(job) = self.file_check_pending.take() {
                        self.queue_file_check(job);
                    }
                }
                if result.generation == self.changes_generation
                    && result.session_id == *runtime.projection().session_id()
                {
                    if self.last_prompt.take().is_some() {
                        writeln!(self.diagnostics)?;
                    }
                    match result.result {
                        Ok(comparison) => {
                            for line in file_checks::comparison(&result.check, &comparison) {
                                writeln!(self.diagnostics, "{line}")?;
                            }
                            self.diagnostics.flush()?;
                        }
                        Err(error) => {
                            self.problem(runtime, &cli_problem("cli.file_check_failed", &error))?
                        }
                    }
                }
                if matches!(self.finish_or_prompt(runtime)?, OwnerControl::Exit) {
                    OwnerAction::Exit
                } else {
                    OwnerAction::Ignore
                }
            }
            CliInput::Line(line) => {
                self.last_prompt = None;
                let action = self.line_action(runtime, line)?;
                if matches!(&action, OwnerAction::Ignore)
                    && matches!(self.finish_or_prompt(runtime)?, OwnerControl::Exit)
                {
                    OwnerAction::Exit
                } else {
                    action
                }
            }
        };
        if !matches!(
            &action,
            OwnerAction::Exit
                | OwnerAction::ExitWithoutSaving
                | OwnerAction::SwitchSession { .. }
                | OwnerAction::ApplyConfiguration
        ) {
            let now = Instant::now();
            let update = self.task_wait.poll(runtime, now)?;
            self.present_task_wait_update(runtime, update)?;
            self.save_composer_if_due(runtime, now)?;
            self.save_recovery_if_due(runtime, now)?;
        }
        Ok(action)
    }

    fn accepted(&mut self, _metadata: &Self::Metadata) -> io::Result<()> {
        if self.background_interrupt_pending {
            self.background_interrupt_pending = false;
            if !self.json {
                writeln!(
                    self.diagnostics,
                    "Interrupted and reaped owner-local background tasks."
                )?;
                self.diagnostics.flush()?;
            }
        }
        Ok(())
    }

    fn turn_guidance_unapplied(
        &mut self,
        runtime: &mut SessionRuntime,
        guidance: &PendingTurnGuidance,
    ) -> io::Result<()> {
        self.problem(runtime, &crate::owner::guidance_unapplied_problem(guidance))
    }

    fn input_compaction_dispatch(&mut self, command_id: &CommandId, sent: Option<bool>) {
        if let Some(pending) = &mut self.pending_submission
            && pending.command_id == *command_id
        {
            pending.compaction_dispatched = sent;
        }
    }

    fn interactive_input_settled(
        &mut self,
        _runtime: &SessionRuntime,
        outcome: &crate::session::InteractiveInputOutcome,
    ) -> io::Result<()> {
        use crate::session::InteractiveInputOutcome;

        let settled_id = match outcome {
            InteractiveInputOutcome::Accepted { command_id } => Some(command_id),
            InteractiveInputOutcome::Recovered(item) => match &item.attempt {
                InputAttempt::StartTurn { command_id, .. }
                | InputAttempt::Guidance { command_id, .. } => Some(command_id),
                InputAttempt::Enqueue { .. } => None,
            },
            InteractiveInputOutcome::InProgress { .. }
            | InteractiveInputOutcome::PendingGuidance(_) => None,
        };
        if let Some(pending) = &mut self.pending_submission
            && settled_id == Some(&pending.command_id)
        {
            if self.one_turn
                && self.json
                && !self.session_command
                && let InteractiveInputOutcome::Recovered(item) = outcome
            {
                let reason = item.reason.as_deref().unwrap_or("Input was not accepted.");
                self.run_input_failure = Some(if item.state == RecoveredInputState::Rejected {
                    RunInputFailure::recovered(
                        &self.view.session_id,
                        reason,
                        pending.compaction_dispatched,
                    )
                } else {
                    RunInputFailure::unconfirmed(&self.view.session_id, reason)
                });
            }
            pending.settled = true;
            self.last_input_failed = matches!(outcome, InteractiveInputOutcome::Recovered(_));
        }
        match outcome {
            InteractiveInputOutcome::Recovered(item) => {
                if !self.json {
                    let status = if item.state == RecoveredInputState::Unknown {
                        "Input outcome is unknown"
                    } else {
                        "Input was not accepted"
                    };
                    writeln!(
                        self.diagnostics,
                        "{status}; see /draft list for recovered {}.",
                        terminal_text(&item.recovery_id)
                    )?;
                    if self.one_turn {
                        write_recovered_input_details(&mut *self.diagnostics, item, None)?;
                    }
                }
            }
            InteractiveInputOutcome::PendingGuidance(_) => {
                writeln!(
                    self.diagnostics,
                    "Guidance is pending for the current Turn."
                )?;
            }
            InteractiveInputOutcome::Accepted { .. }
            | InteractiveInputOutcome::InProgress { .. } => {}
        }
        self.diagnostics.flush()
    }

    fn queued_follow_up(
        &mut self,
        runtime: &SessionRuntime,
    ) -> io::Result<Option<OwnerAction<()>>> {
        if runtime.unconfirmed_input_reservation().is_some() {
            self.queue_paused = true;
            return Ok(None);
        }
        if self.queue_paused || !can_resume_follow_ups(runtime) {
            return Ok(None);
        }
        Ok(self
            .follow_ups
            .front()
            .cloned()
            .map(|submission| self.start_queued_submission(runtime, submission)))
    }

    fn state_changed(
        &mut self,
        runtime: &SessionRuntime,
        _cursor: EventSequence,
    ) -> io::Result<OwnerControl> {
        let previous_entries = self.view.ledger_entries;
        let previous_plan = self.view.plan.clone();
        let previous_attempt_diagnostics = self.view.attempt_diagnostics.clone();
        let previous_retry = self.view.runtime.current_provider_retry.clone();
        runtime.update_product_view(&mut self.view);
        if let Some((submitted_version, command, baseline)) = self.pending_local_shell.as_ref()
            && self.view.items.iter().any(|item| {
                item.ledger_index >= *baseline as u64
                    && matches!(
                        &item.content,
                        ProductViewContent::LocalShell(shell) if shell.command == *command
                    )
            })
        {
            if let Some(ordinary_input) = self.shell_composer_input.take() {
                self.rejected_input = ordinary_input;
            } else if self.composer_version == *submitted_version {
                self.rejected_input = None;
                self.advance_composer_version();
                self.reset_composer_autosave();
            }
            self.pending_local_shell = None;
            self.local_shell_live_tail = None;
        }
        self.sync_provider_activity(Instant::now());
        self.sync_permission_review_notice()?;
        let current_turn_id = runtime
            .projection()
            .current_turn()
            .map(|turn| turn.id().clone());
        let suppressed_user_turn_id = self
            .pending_submission
            .as_ref()
            .filter(|pending| {
                pending.suppress_user_body_render
                    && current_turn_id.as_ref() == Some(&pending.turn_id)
            })
            .map(|pending| pending.turn_id.clone());
        self.sync_durable_queue(runtime)?;
        if !self.json {
            if let Some(retry) = self.view.runtime.current_provider_retry.as_ref()
                && previous_retry.as_ref() != Some(retry)
            {
                writeln!(
                    self.diagnostics,
                    "Provider request failed: {}",
                    terminal_text(&retry.terminal_cause.summary())
                )?;
                writeln!(
                    self.diagnostics,
                    "Retry 1/1 scheduled no earlier than {}. Use {} to stop waiting.",
                    crate::view::retry_time_utc(retry.retry_at_unix_ms),
                    if self.one_turn {
                        "Ctrl+C"
                    } else {
                        "/interrupt"
                    }
                )?;
                self.diagnostics.flush()?;
            }
            for (attempt_id, diagnostics) in &self.view.attempt_diagnostics {
                let previous = previous_attempt_diagnostics
                    .iter()
                    .find(|(previous_id, _)| previous_id == attempt_id)
                    .map(|(_, diagnostics)| diagnostics);
                for diagnostic in diagnostics
                    .iter()
                    .filter(|diagnostic| previous.is_none_or(|items| !items.contains(diagnostic)))
                {
                    writeln!(
                        self.diagnostics,
                        "Provider diagnostic: {} (disposition={:?})",
                        terminal_text(&diagnostic.human_summary()),
                        diagnostic.disposition
                    )?;
                }
            }
            let single_turn_human = self.single_turn_human();
            let live_assistant_is_durable =
                !single_turn_human && self.live_assistant_is_durable(previous_entries);
            if !single_turn_human
                && !live_assistant_is_durable
                && self.live_text_needs_terminal_marker()
            {
                let marker = if self
                    .view
                    .current_attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.response_rejection.is_some())
                {
                    "[response not accepted locally; not saved]"
                } else if self
                    .live_attempt
                    .as_ref()
                    .and_then(|attempt| self.view.provider_observation(attempt))
                    .is_some_and(|content| {
                        matches!(content,
                    ProductViewContent::ProviderObservation { items, .. } if !items.is_empty())
                    })
                {
                    "[unfinished; observation saved; use /partial]"
                } else {
                    "[unfinished; not saved]"
                };
                writeln!(self.output, "{marker}")?;
                self.output.flush()?;
                self.clear_live_text();
            }
            let active_turn_id = active_turn_for_view(&self.view);
            for item in self
                .view
                .items
                .iter()
                .filter(|item| item.updated_at >= previous_entries as u64)
            {
                if let Some(suppressed_turn_id) = &suppressed_user_turn_id
                    && let ProductViewContent::User {
                        turn_id,
                        text,
                        attachments,
                        ..
                    } = &item.content
                    && turn_id == suppressed_turn_id
                {
                    render_user_item(&mut *self.diagnostics, text, attachments, false)?;
                    continue;
                }
                if let ProductViewContent::LocalShell(shell) = &item.content {
                    let first_render = self.rendered_local_shells.insert(shell.turn_id.clone());
                    if first_render {
                        render_item(
                            &mut *self.output,
                            &mut *self.diagnostics,
                            item,
                            active_turn_id,
                            self.view.plan.as_ref(),
                            previous_plan.as_ref(),
                            false,
                        )?;
                    } else if shell.outcome.is_some() {
                        render_local_shell_result(&mut *self.diagnostics, shell)?;
                    }
                    continue;
                }
                if single_turn_human {
                    match &item.content {
                        ProductViewContent::Assistant { text, .. }
                            if self.is_committed_final_assistant_item(item) =>
                        {
                            render_committed_final_assistant(&mut *self.output, text)?;
                        }
                        ProductViewContent::Assistant { text, .. } => {
                            writeln!(self.diagnostics, "Agent > {}", terminal_text(text))?;
                            self.diagnostics.flush()?;
                        }
                        _ => {
                            let mut sink = io::sink();
                            render_item(
                                &mut sink,
                                &mut *self.diagnostics,
                                item,
                                active_turn_id,
                                self.view.plan.as_ref(),
                                previous_plan.as_ref(),
                                false,
                            )?;
                        }
                    }
                    continue;
                }
                if live_assistant_is_durable && self.is_live_assistant_item(item) {
                    continue;
                }
                render_item(
                    &mut *self.output,
                    &mut *self.diagnostics,
                    item,
                    active_turn_id,
                    self.view.plan.as_ref(),
                    previous_plan.as_ref(),
                    false,
                )?;
            }
            if live_assistant_is_durable {
                self.clear_live_text();
            }
            if turn_in_progress(runtime) {
                if self.current_tool_execution() {
                    self.activity("running tool")?;
                } else if self
                    .view
                    .current_attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.outcome.is_none())
                    && (self.last_activity.is_none()
                        || self.view.last_context.as_ref().is_some_and(|context| {
                            context.active && context.kind == ContextDispatchKindView::Compaction
                        }))
                {
                    self.activity(
                        if self.view.last_context.as_ref().is_some_and(|context| {
                            context.active && context.kind == ContextDispatchKindView::Compaction
                        }) {
                            "compacting context"
                        } else {
                            "waiting for provider response"
                        },
                    )?;
                }
            }
        }
        if self
            .pending_submission
            .as_ref()
            .is_some_and(|pending| pending.settled)
        {
            self.pending_submission = None;
        }
        if self.coding_child_prompt.is_none()
            && self
                .view
                .runtime
                .turn
                .as_ref()
                .is_none_or(|turn| turn.pending_approvals.is_empty())
        {
            self.approval_focus.clear_foreground();
        }
        self.finish_or_prompt(runtime)
    }

    fn mcp_reload_loading(&mut self, server: Option<&str>) -> io::Result<()> {
        match server {
            Some(server) => writeln!(
                self.diagnostics,
                "Loading {}…",
                crate::terminal_text::terminal_text(server)
            )?,
            None => writeln!(self.diagnostics, "Reloading MCP servers…")?,
        }
        self.diagnostics.flush()
    }

    fn mcp_reloaded(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        writeln!(self.diagnostics, "MCP registry reloaded for this Session.")?;
        self.render_mcp_status(runtime)?;
        self.state_changed(runtime, runtime.cursor())
    }

    fn provider_commentary<'a>(
        &mut self,
        attempt_id: &ModelAttemptId,
        items: impl Iterator<Item = &'a codepursuit_protocol::AssistantItemId>,
    ) {
        if self.single_turn_human() {
            self.commentary = Some((attempt_id.clone(), items.cloned().collect()));
        }
    }

    fn wants_live_signals(&self) -> bool {
        !self.json
    }

    fn live_signal(
        &mut self,
        signal: ProviderLiveSignal,
        _stats: LiveSignalStats,
    ) -> io::Result<()> {
        let now = Instant::now();
        if let Some(activity) = self
            .provider_activity
            .as_mut()
            .filter(|activity| activity.attempt_id == signal.attempt_id)
        {
            activity.observe_bytes(signal.response_bytes, now);
        }
        let compaction = self.view.last_context.as_ref().is_some_and(|context| {
            context.kind == ContextDispatchKindView::Compaction
                && context.attempt_id == signal.attempt_id
        });
        if self.live_attempt.as_ref() != Some(&signal.attempt_id) {
            self.finish_live_text()?;
            self.live_attempt = Some(signal.attempt_id.clone());
            self.live_text.clear();
        }
        if self.single_turn_human() || self.reduced_motion {
            // Render accepted items from the ProductView and keep activity status here.
            self.clear_live_text();
        } else if compaction {
            // Compaction assistant text is an internal continuation summary,
            // not a user-facing Agent response. Keep the live snapshot out of
            // the CLI stream while retaining the activity marker and metrics.
            self.live_text.clear();
        } else if let Some(suffix) = signal
            .assistant_text
            .strip_prefix(self.live_text.as_str())
            .filter(|suffix| !suffix.is_empty())
        {
            if !self.live_line_open {
                write!(self.output, "Agent > ")?;
                self.live_line_open = true;
            }
            write!(self.output, "{}", terminal_text(suffix))?;
            self.output.flush()?;
            self.live_text = signal.assistant_text.clone();
        }
        let phase = if compaction {
            "compacting context"
        } else if !signal.tool_calls.is_empty() {
            "calling tools"
        } else if !signal.assistant_text.trim().is_empty() {
            "responding"
        } else if signal.response_bytes > 0 || !signal.public_reasoning.trim().is_empty() {
            "receiving response"
        } else {
            "waiting for provider response"
        };
        self.activity(phase)
    }

    fn live_finished(&mut self, _stats: LiveSignalStats) -> io::Result<()> {
        self.clear_provider_activity();
        self.finish_live_text()
    }

    fn wants_process_output(&self) -> bool {
        !self.json
    }

    fn process_output(&mut self, output: ProcessLiveOutput) -> io::Result<()> {
        match &output.owner {
            ProcessOutputOwner::Tool(tool_call_id) if self.is_research_tool(tool_call_id) => {
                return self.activity("research");
            }
            ProcessOutputOwner::LocalShell(turn_id) => {
                let tail = self
                    .local_shell_live_tail
                    .get_or_insert_with(|| (turn_id.clone(), String::new(), String::new(), 0, 0));
                if tail.0 != *turn_id {
                    *tail = (turn_id.clone(), String::new(), String::new(), 0, 0);
                }
                let stdout = process_output_delta(&tail.1, &output.stdout);
                let stderr = process_output_delta(&tail.2, &output.stderr);
                if !stdout.is_empty() {
                    writeln!(self.diagnostics, "  stdout: {}", terminal_text(&stdout))?;
                }
                if !stderr.is_empty() {
                    writeln!(self.diagnostics, "  stderr: {}", terminal_text(&stderr))?;
                }
                if output.stdout_omitted_bytes > tail.3 {
                    writeln!(
                        self.diagnostics,
                        "  stdout: … {} earlier bytes omitted",
                        output.stdout_omitted_bytes
                    )?;
                }
                if output.stderr_omitted_bytes > tail.4 {
                    writeln!(
                        self.diagnostics,
                        "  stderr: … {} earlier bytes omitted",
                        output.stderr_omitted_bytes
                    )?;
                }
                tail.1 = output.stdout;
                tail.2 = output.stderr;
                tail.3 = output.stdout_omitted_bytes;
                tail.4 = output.stderr_omitted_bytes;
                self.diagnostics.flush()?;
                return self.activity("running local shell");
            }
            ProcessOutputOwner::Tool(_) => {}
        }
        let phase = match (output.stdout.is_empty(), output.stderr.is_empty()) {
            (false, false) => "process output (stdout/stderr)",
            (false, true) => "process output (stdout)",
            (true, false) => "process output (stderr)",
            (true, true) => "process output",
        };
        self.activity(phase)
    }

    fn problem(
        &mut self,
        runtime: &mut SessionRuntime,
        problem: &InterfaceProblem,
    ) -> io::Result<()> {
        if let Some(failure) = &mut self.run_input_failure {
            failure.record_problem(problem);
        }
        self.pending_local_shell = None;
        if problem.code == "input_draft.save_failed"
            && let Some(edit) = &self.recovery_edit
        {
            self.recovery_autosave.failed(
                edit.edit_version,
                problem.message.clone(),
                problem
                    .message
                    .starts_with("The unsent input draft save outcome is unknown:"),
            );
            self.sync_autosave_tick();
        }
        if let Some(queue_id) = self.pending_queued_start.take() {
            self.queue_paused = true;
            self.sync_durable_queue(runtime)?;
            if self.follow_ups.iter().any(|item| item.queue_id == queue_id) {
                writeln!(
                    self.diagnostics,
                    "Follow-up not sent. Its captured attachments remain unchanged. Use /queue to inspect and /queue send to retry; use /queue recall only if you want to edit the message or attachments, then refresh changed line ranges with /attach-lines. /queue clear discards it."
                )?;
            } else {
                writeln!(
                    self.diagnostics,
                    "Queue start did not finish normally; follow-ups are paused. Use /queue to inspect the current durable queue."
                )?;
            }
        }
        // Review leaves the approval pending. A skipped retry still needs the
        // terminal snapshot to report the original error and usage.
        if self.one_turn
            && problem.code.starts_with("session.")
            && !matches!(
                problem.code.as_str(),
                "session.permission_review" | "session.provider_retry_unavailable"
            )
        {
            self.exit = Some(RunExit::Failed);
        }
        if matches!(
            problem.code.as_str(),
            "session.compaction_failed"
                | "session.compaction_response_replay_capacity_exceeded"
                | "session.compaction_response_assistant_text_capacity_exceeded"
                | "session.compaction_response_tool_arguments_capacity_exceeded"
        ) {
            self.pause_queue()?;
        }
        self.write_problem(problem)
    }
}

impl CliAdapter<'_> {
    fn is_json_run(&self) -> bool {
        self.one_turn && self.json && !self.session_command
    }

    fn reject_blocked_run(&mut self) -> OwnerControl {
        self.run_input_failure = Some(RunInputFailure::rejected(
                Some(self.view.session_id.clone()),
                InterfaceProblem {
                    code: "session.action_required".into(),
                    cause_class: InterfaceCauseClass::Conflict,
                    message: "The previous turn needs attention. This input was not submitted.".into(),
                    remediation: "Use inspect to check the previous turn, then resume the session before submitting new input.".into(),
                },
            ));
        self.exit = Some(RunExit::ActionRequired);
        OwnerControl::Exit
    }

    fn present_initial_state(
        &mut self,
        runtime: &SessionRuntime,
        fork_source: Option<&SessionForkSource>,
    ) -> io::Result<OwnerControl> {
        let pending_decision = self.view.runtime.turn.as_ref().is_some_and(|turn| {
            !turn.pending_approvals.is_empty()
                || turn.pending_interaction.is_some()
                || turn.state == SnapshotTurnState::RecoveryRequired
        });
        let unfinished_turn = self.view.runtime.turn.as_ref().is_some_and(|turn| {
            matches!(
                turn.state,
                SnapshotTurnState::Active
                    | SnapshotTurnState::Interrupting
                    | SnapshotTurnState::Committing
            )
        });
        if !self.one_turn && self.interactive && !pending_decision && !unfinished_turn {
            let active_turn_id = active_turn_for_view(&self.view);
            for item in &self.view.items {
                if let ProductViewContent::LocalShell(shell) = &item.content {
                    self.rendered_local_shells.insert(shell.turn_id.clone());
                }
                render_item(
                    &mut *self.output,
                    &mut *self.diagnostics,
                    item,
                    active_turn_id,
                    self.view.plan.as_ref(),
                    None,
                    false,
                )?;
            }
        }
        if let Some(source) = fork_source {
            writeln!(
                self.diagnostics,
                "{}",
                terminal_text(&crate::owner::fork_notice(source, &self.view.session_id))
            )?;
            self.diagnostics.flush()?;
        }
        self.restore_input_draft(runtime)?;
        self.sync_durable_queue(runtime)?;
        if !runtime.recovered_inputs().is_empty() && !self.json {
            writeln!(
                self.diagnostics,
                "Recovered inputs: {}. Use /draft list to inspect; none were sent on reopen.",
                runtime.recovered_inputs().len()
            )?;
        }
        if !self.follow_ups.is_empty() {
            self.queue_paused = true;
        }
        if self.interactive {
            writeln!(
                self.diagnostics,
                "{}",
                terminal_text(&crate::model_settings::summary(runtime))
            )?;
            writeln!(
                self.diagnostics,
                "Collaboration mode: {}",
                cli_collaboration_mode_name(runtime.collaboration_mode())
            )?;
        }
        if self.is_json_run() && (pending_decision || unfinished_turn) {
            return Ok(self.reject_blocked_run());
        }
        if pending_decision {
            return self.finish_or_prompt(runtime);
        }
        if unfinished_turn {
            if self.json {
                write_cli_view(self.output, &self.view)?;
            } else {
                self.write_problem(&action_required_problem(
                    "the existing Turn requires explicit recovery",
                    InterfaceCauseClass::Recovery,
                ))?;
            }
            self.exit = Some(RunExit::ActionRequired);
            return Ok(OwnerControl::Exit);
        }
        if !self.one_turn && self.interactive {
            if self.view.runtime.turn.is_none()
                && !self.recovery_edit_active()
                && self.unsubmitted.is_none()
            {
                writeln!(
                    self.diagnostics,
                    "{}",
                    ui_text(
                        "Enter sends one line · /help commands · /help zh 中文快速上手 · /help en",
                        "按 Enter 发送一行 · /help 查看命令 · /help zh 中文快速上手 · /help en"
                    )
                )?;
            }
            return self.finish_or_prompt(runtime);
        }
        Ok(OwnerControl::Continue)
    }

    fn fork_action(
        &mut self,
        runtime: &mut SessionRuntime,
        input: &str,
    ) -> io::Result<OwnerAction<()>> {
        match parse_fork_command(input) {
            Ok(ForkCommand::Current) => Ok(OwnerAction::SwitchSession {
                destination: SessionDestination::ForkCurrent,
            }),
            Ok(ForkCommand::Requests) => {
                let requests = runtime.fork_requests();
                if requests.is_empty() {
                    writeln!(
                        self.diagnostics,
                        "No user requests to select in this Session."
                    )?;
                } else {
                    writeln!(
                        self.diagnostics,
                        "Fork before a request (Session {} revision {}):",
                        terminal_text(runtime.projection().session_id().as_str()),
                        runtime.projection().revision().0,
                    )?;
                    for (index, request) in requests.iter().enumerate() {
                        writeln!(
                            self.diagnostics,
                            "  {}. {}",
                            index + 1,
                            terminal_text(&fork_request_preview(request)),
                        )?;
                    }
                    writeln!(
                        self.diagnostics,
                        "Use /fork --from N to confirm. The old request becomes an unsent draft; current files remain shared without rollback. Continue normally to cancel."
                    )?;
                }
                self.fork_requests = Some(requests);
                self.diagnostics.flush()?;
                Ok(OwnerAction::Ignore)
            }
            Ok(ForkCommand::BeforeRequest(number)) => {
                let requests = self
                    .fork_requests
                    .get_or_insert_with(|| runtime.fork_requests());
                match select_fork_request(requests, number, runtime) {
                    Ok(request) => Ok(OwnerAction::SwitchSession {
                        destination: SessionDestination::ForkBeforeRequest(request),
                    }),
                    Err(message) => {
                        self.problem(runtime, &cli_problem("cli.invalid_fork_request", message))?;
                        Ok(OwnerAction::Ignore)
                    }
                }
            }
            Err(message) => {
                self.problem(runtime, &cli_problem("cli.invalid_fork_command", message))?;
                Ok(OwnerAction::Ignore)
            }
        }
    }

    fn report_unconfirmed_coding_child_response(&mut self) -> io::Result<bool> {
        let Some(response) = self.coding_child_submitted_response.take() else {
            return Ok(false);
        };
        writeln!(
            self.diagnostics,
            "The child approval response was not confirmed; it was not sent again."
        )?;
        if let Some(note) = response.rejection_note.as_deref() {
            writeln!(
                self.diagnostics,
                "Unconfirmed rejection note (copy if needed):"
            )?;
            writeln!(self.diagnostics, "{}", terminal_text(note))?;
        }
        Ok(true)
    }

    fn restore_input_draft(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        self.restore_recovery_edit(runtime)?;
        if self.input_draft_loaded {
            return Ok(());
        }
        if !self.interactive || self.one_turn {
            self.input_draft_loaded = true;
            return Ok(());
        }
        match runtime.input_draft() {
            Ok(Some(draft)) => {
                self.input_draft_loaded = true;
                self.composer_version = draft.version;
                self.reset_composer_autosave();
                let has_input = !draft.input.is_empty() || !draft.attachments.is_empty();
                if !draft.input.is_empty() && self.rejected_input.is_none() {
                    self.rejected_input = Some(draft.input.clone());
                }
                let saved_attachments = draft.attachments.clone();
                for attachment in draft.attachments {
                    if !self.attachments.contains(&attachment) {
                        self.attachments.push(attachment);
                    }
                }
                if self.attachments != saved_attachments {
                    self.advance_composer_version();
                    self.observe_composer_change();
                }
                if has_input {
                    writeln!(
                        self.diagnostics,
                        "Restored unsent input for Session {}; nothing was sent. Use /retry to send it, type a replacement, or /draft clear.",
                        terminal_text(runtime.projection().session_id().as_str())
                    )?;
                    if let Some(input) = &self.rejected_input {
                        writeln!(self.diagnostics, "{}", terminal_text(input))?;
                    }
                    for attachment in &self.attachments {
                        writeln!(
                            self.diagnostics,
                            "  attachment: {}",
                            terminal_text(&attachment.display_label())
                        )?;
                    }
                    self.diagnostics.flush()?;
                }
            }
            Ok(None) => match runtime.input_draft_version() {
                Ok(version) => {
                    self.composer_version = version;
                    self.input_draft_loaded = true;
                    self.reset_composer_autosave();
                    if !self.attachments.is_empty() {
                        self.advance_composer_version();
                        self.observe_composer_change();
                    }
                }
                Err(error) => {
                    writeln!(
                        self.diagnostics,
                        "Could not restore the input version: {}",
                        terminal_text(&error.to_string())
                    )?;
                }
            },
            Err(error) => {
                writeln!(
                    self.diagnostics,
                    "Could not restore this Session's unsent input draft: {}. This failed read did not change the stored value; repair storage before relying on the retained draft.",
                    terminal_text(&error.to_string())
                )?;
                self.diagnostics.flush()?;
            }
        }
        Ok(())
    }

    fn restore_recovery_edit(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        if self.recovery_edit_loaded {
            return Ok(());
        }
        if !self.interactive || self.one_turn {
            self.recovery_edit_loaded = true;
            return Ok(());
        }
        match runtime.recovery_edit() {
            Ok(edit) => {
                self.recovery_edit_loaded = true;
                self.recovery_autosave
                    .reset(edit.as_ref().map_or(0, |edit| edit.edit_version));
                if let Some(edit) = &edit {
                    writeln!(
                        self.diagnostics,
                        "Restored recovery edit {}. Use /draft save or /draft cancel.",
                        terminal_text(&edit.recovery_id)
                    )?;
                    writeln!(self.diagnostics, "{}", terminal_text(&edit.input))?;
                    for attachment in &edit.attachments {
                        writeln!(
                            self.diagnostics,
                            "  attachment: {}",
                            terminal_text(&attachment.display_label())
                        )?;
                    }
                    self.diagnostics.flush()?;
                }
                self.recovery_edit = edit;
                self.sync_autosave_tick();
            }
            Err(error) => {
                writeln!(
                    self.diagnostics,
                    "Could not restore this Session's recovery edit: {}. Repair storage before editing a recovered input.",
                    terminal_text(&error.to_string())
                )?;
                self.diagnostics.flush()?;
            }
        }
        Ok(())
    }

    fn composer_autosave_enabled(&self) -> bool {
        self.interactive
            && !self.one_turn
            && self.input_draft_loaded
            && !self.skip_input_draft_saving
    }

    fn recovery_autosave_enabled(&self) -> bool {
        self.interactive
            && !self.one_turn
            && !self.skip_input_draft_saving
            && self.recovery_edit.is_some()
    }

    fn recovery_edit_active(&self) -> bool {
        self.recovery_edit.is_some()
            && !self.view.runtime.turn.as_ref().is_some_and(|turn| {
                !turn.pending_approvals.is_empty() || turn.pending_interaction.is_some()
            })
    }

    fn sync_autosave_tick(&self) {
        self.autosave_tick_enabled.store(
            self.task_wait.is_pending()
                || (self.composer_autosave_enabled()
                    && matches!(
                        self.composer_autosave.status(),
                        ComposerAutosaveStatus::Pending { .. }
                    ))
                || (self.recovery_autosave_enabled()
                    && matches!(
                        self.recovery_autosave.status(),
                        ComposerAutosaveStatus::Pending { .. }
                    )),
            Ordering::Release,
        );
    }

    fn reset_composer_autosave(&mut self) {
        self.composer_autosave.reset(self.composer_version);
        self.sync_autosave_tick();
    }

    fn observe_composer_change(&mut self) {
        if self.composer_autosave_enabled() {
            self.composer_autosave
                .observe(self.composer_version, Instant::now());
            self.sync_autosave_tick();
        }
    }

    fn observe_recovery_change(&mut self) {
        if self.recovery_autosave_enabled()
            && let Some(edit) = &self.recovery_edit
        {
            self.recovery_autosave
                .observe(edit.edit_version, Instant::now());
            self.sync_autosave_tick();
        }
    }

    fn active_attachments_changed(&mut self) {
        if let Some(edit) = &mut self.recovery_edit {
            edit.edit_version = edit
                .edit_version
                .checked_add(1)
                .expect("recovery edit version cannot be exhausted during a Session");
            self.observe_recovery_change();
        } else if let Some(item) = &mut self.unsubmitted {
            item.version = item
                .version
                .checked_add(1)
                .expect("unsubmitted input version cannot be exhausted during a Session");
        } else {
            self.advance_composer_version();
            self.observe_composer_change();
        }
    }

    fn recovery_save_failed(
        &mut self,
        version: u64,
        error: &crate::session::SessionRuntimeError,
    ) -> io::Result<()> {
        let outcome_unknown = matches!(
            error,
            crate::session::SessionRuntimeError::Storage(
                codepursuit_storage::SqliteJournalError::SessionInputDraftOutcomeUnknown { .. }
            )
        );
        self.recovery_autosave
            .failed(version, error.to_string(), outcome_unknown);
        self.sync_autosave_tick();
        let status = if outcome_unknown {
            "The recovery edit save outcome is unknown"
        } else {
            "Could not save the recovery edit"
        };
        writeln!(
            self.diagnostics,
            "{status}: {}. Automatic saving is paused; use /draft save or /draft cancel to retry.",
            terminal_text(&error.to_string())
        )?;
        self.diagnostics.flush()
    }

    fn save_recovery_if_due(
        &mut self,
        runtime: &mut SessionRuntime,
        now: Instant,
    ) -> io::Result<()> {
        if !self.recovery_autosave_enabled() {
            return Ok(());
        }
        let Some(version) = self.recovery_autosave.due(now) else {
            return Ok(());
        };
        let edit = self.recovery_edit.as_ref().expect("recovery edit is open");
        match runtime.save_recovery_edit_snapshot(edit) {
            Ok(()) => {
                self.recovery_autosave.saved(version);
                self.sync_autosave_tick();
                Ok(())
            }
            Err(error) => self.recovery_save_failed(version, &error),
        }
    }

    fn composer_autosave_snapshot(&self, version: u64) -> SessionInputDraft {
        let input = self
            .shell_composer_input
            .as_ref()
            .unwrap_or(&self.rejected_input);
        SessionInputDraft {
            version,
            input: input.clone().unwrap_or_default(),
            attachments: self.attachments.clone(),
        }
    }

    fn composer_save_failed(
        &mut self,
        version: u64,
        reason: String,
        outcome_unknown: bool,
    ) -> io::Result<()> {
        self.composer_autosave
            .failed(version, reason.clone(), outcome_unknown);
        self.sync_autosave_tick();
        let status = if outcome_unknown {
            "The ordinary composer save outcome is unknown"
        } else {
            "Could not save the ordinary composer"
        };
        writeln!(
            self.diagnostics,
            "{status}: {}. Automatic saving is paused; use /draft save to retry or /exit to save when closing.",
            terminal_text(&reason)
        )?;
        self.diagnostics.flush()
    }

    fn save_composer_if_due(
        &mut self,
        runtime: &mut SessionRuntime,
        now: Instant,
    ) -> io::Result<()> {
        if !self.composer_autosave_enabled() {
            return Ok(());
        }
        let Some(version) = self.composer_autosave.due(now) else {
            return Ok(());
        };
        self.save_composer_version(runtime, version)
    }

    fn save_composer_version(
        &mut self,
        runtime: &mut SessionRuntime,
        version: u64,
    ) -> io::Result<()> {
        let draft = self.composer_autosave_snapshot(version);
        match runtime.save_composer_draft(&draft) {
            Ok(()) => {
                self.composer_autosave.saved(version);
                self.sync_autosave_tick();
                Ok(())
            }
            Err(error) => {
                if runtime
                    .unconfirmed_input_reservation()
                    .is_some_and(|pending| {
                        matches!(
                            pending.source.as_ref(),
                            Some(InputConsumption::Composer { .. })
                        )
                    })
                {
                    self.reservation_paused_composer_autosave = true;
                }
                let outcome_unknown = matches!(
                    &error,
                    crate::session::SessionRuntimeError::Storage(
                        codepursuit_storage::SqliteJournalError::SessionInputDraftOutcomeUnknown { .. }
                    )
                );
                self.composer_save_failed(version, error.to_string(), outcome_unknown)
            }
        }
    }

    fn save_ordinary_composer(&mut self, runtime: &mut SessionRuntime) -> io::Result<()> {
        if !self.composer_autosave_enabled() {
            writeln!(
                self.diagnostics,
                "Cannot save the ordinary composer until the original draft can be restored."
            )?;
            return Ok(());
        }
        let now = Instant::now();
        self.composer_autosave.retry(now);
        if matches!(
            self.composer_autosave.status(),
            ComposerAutosaveStatus::Saved { .. }
        ) && runtime
            .unconfirmed_input_reservation()
            .is_some_and(|pending| {
                matches!(
                    pending.source.as_ref(),
                    Some(InputConsumption::Composer { .. })
                )
            })
        {
            // Even a formerly saved version may have been tombstoned by the
            // unconfirmed reservation. Let Session report the save barrier.
            self.save_composer_version(runtime, self.composer_version)?;
        } else {
            self.save_composer_if_due(runtime, now)?;
        }
        if matches!(
            self.composer_autosave.status(),
            ComposerAutosaveStatus::Saved { .. }
        ) {
            writeln!(self.diagnostics, "Saved ordinary composer.")?;
        }
        self.sync_autosave_tick();
        Ok(())
    }

    fn advance_composer_version(&mut self) {
        self.composer_version = self
            .composer_version
            .checked_add(1)
            .expect("composer version cannot be exhausted during a Session");
    }

    fn replace_unsubmitted_input(&mut self, input: String) {
        if let Some(item) = &mut self.unsubmitted
            && item.input != input
        {
            item.version = item
                .version
                .checked_add(1)
                .expect("unsubmitted input version cannot be exhausted during a Session");
            item.input = input;
        }
    }

    fn report_unconfirmed_reservation(&mut self, runtime: &SessionRuntime) -> io::Result<bool> {
        let Some(pending) = runtime.unconfirmed_input_reservation() else {
            return Ok(false);
        };
        writeln!(
            self.diagnostics,
            "Input reservation is unconfirmed: {}. Use /retry to continue the original request or /draft cancel to cancel it.",
            terminal_text(&pending.reason)
        )?;
        if let Some(InputConsumption::Composer { version }) = pending.source.as_ref()
            && self.composer_version > *version
        {
            writeln!(
                self.diagnostics,
                "New composer edits are not saved while the original reservation is unconfirmed."
            )?;
        }
        self.diagnostics.flush()?;
        Ok(true)
    }

    fn remember_unconfirmed_guidance(&mut self, runtime: &SessionRuntime) {
        if runtime.unconfirmed_input_reservation().is_some()
            && let Some(item) = &self.unsubmitted
        {
            self.unconfirmed_unsubmitted = Some((item.recovery_id.clone(), item.version));
        }
    }

    fn resume_composer_after_reservation(&mut self) {
        if self.reservation_paused_composer_autosave {
            self.reservation_paused_composer_autosave = false;
            self.composer_autosave.retry(Instant::now());
            self.sync_autosave_tick();
        }
    }

    fn apply_reservation_receipt(&mut self, receipt: &crate::session::InputReservationReceipt) {
        if let Some((id, version)) = self.unconfirmed_unsubmitted.take()
            && self
                .unsubmitted
                .as_ref()
                .is_some_and(|item| item.recovery_id == id && item.version == version)
        {
            self.unsubmitted = None;
        }
        if let Some(InputConsumption::Composer { version }) = &receipt.source
            && self.composer_version == *version
        {
            self.rejected_input = None;
            self.attachments.clear();
            self.shell_composer_input = None;
            self.advance_composer_version();
            self.reservation_paused_composer_autosave = false;
            self.reset_composer_autosave();
        } else {
            self.resume_composer_after_reservation();
        }
    }

    fn confirmed_interactive_command(
        &mut self,
        runtime: &SessionRuntime,
        command: RuntimeCommand,
        receipt: crate::session::InputReservationReceipt,
        suppress_user_body_render: bool,
    ) -> OwnerAction<()> {
        let one_turn_input = self.one_turn
            && receipt.source.is_none()
            && matches!(&command, RuntimeCommand::StartTurn { .. });
        self.apply_reservation_receipt(&receipt);
        if one_turn_input {
            self.rejected_input = None;
            self.attachments.clear();
            self.shell_composer_input = None;
        }
        if let RuntimeCommand::StartTurn {
            command_id,
            turn_id,
            ..
        } = &command
        {
            self.pending_submission = Some(PendingCliSubmission {
                turn_id: turn_id.clone(),
                command_id: command_id.clone(),
                compaction_dispatched: Some(false),
                settled: false,
                suppress_user_body_render,
            });
            self.last_activity = None;
            if self.follow_ups.is_empty() {
                self.queue_paused = false;
            }
        }
        self.last_input_failed = false;
        OwnerAction::InteractiveCommand {
            command,
            source: Some(receipt.consumption),
            cursor: runtime.cursor(),
            metadata: (),
        }
    }

    fn retry_unconfirmed_reservation(
        &mut self,
        runtime: &mut SessionRuntime,
    ) -> io::Result<OwnerAction<()>> {
        use crate::session::RetriedInputOutcome;

        let retried = match runtime.retry_unconfirmed_input_reservation() {
            Ok(retried) => retried,
            Err(error) => {
                self.last_input_failed = true;
                writeln!(
                    self.diagnostics,
                    "Could not confirm the original input reservation: {}",
                    terminal_text(&error.to_string())
                )?;
                self.report_unconfirmed_reservation(runtime)?;
                return Ok(OwnerAction::Ignore);
            }
        };
        match retried.outcome {
            RetriedInputOutcome::Command(command) => {
                let suppress = self.input_echoes_to_diagnostics
                    && matches!(
                        retried.receipt.source.as_ref(),
                        Some(InputConsumption::Composer { .. })
                    );
                Ok(self.confirmed_interactive_command(runtime, command, retried.receipt, suppress))
            }
            RetriedInputOutcome::Queued(entry) => {
                self.apply_reservation_receipt(&retried.receipt);
                self.last_input_failed = false;
                self.sync_durable_queue(runtime)?;
                if entry.guidance {
                    self.queue_paused = true;
                    writeln!(
                        self.diagnostics,
                        "Guidance saved in paused /queue; use /queue to inspect and /queue send to submit explicitly."
                    )?;
                } else {
                    writeln!(
                        self.diagnostics,
                        "Queued follow-up for the next Turn. /queue to inspect."
                    )?;
                }
                self.diagnostics.flush()?;
                Ok(OwnerAction::Ignore)
            }
            RetriedInputOutcome::Recovered(item) => {
                self.apply_reservation_receipt(&retried.receipt);
                self.last_input_failed = true;
                let status = if item.state == RecoveredInputState::Unknown {
                    "Input outcome is unknown"
                } else if matches!(&item.attempt, InputAttempt::Enqueue { .. }) {
                    "Input was not queued"
                } else {
                    "Input was not accepted"
                };
                writeln!(
                    self.diagnostics,
                    "{status}; see /draft list for recovered {}. {}",
                    terminal_text(&item.recovery_id),
                    terminal_text(item.reason.as_deref().unwrap_or(""))
                )?;
                self.diagnostics.flush()?;
                Ok(OwnerAction::Ignore)
            }
        }
    }

    fn draft_action(
        &mut self,
        runtime: &mut SessionRuntime,
        command: DraftCommand,
    ) -> io::Result<OwnerAction<()>> {
        use crate::session::{EnqueueInputOutcome, InputCheckOutcome};

        if self.recovery_edit.is_some()
            && !matches!(command, DraftCommand::Save | DraftCommand::Cancel)
        {
            writeln!(self.diagnostics, "Save or cancel the recovery edit first.")?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        if self.unsubmitted.is_some() && matches!(command, DraftCommand::Edit(_)) {
            writeln!(
                self.diagnostics,
                "Save or cancel the unsubmitted guidance before editing another input."
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        match command {
            DraftCommand::List => {
                let input = self.rejected_input.as_deref().unwrap_or("");
                writeln!(
                    self.diagnostics,
                    "Composer: {} · {} attachment(s)",
                    terminal_text(&input_preview(input)),
                    self.attachments.len()
                )?;
                if let Some(item) = &self.unsubmitted {
                    writeln!(
                        self.diagnostics,
                        "Unsubmitted guidance (not saved): {} · {}",
                        terminal_text(&item.recovery_id),
                        terminal_text(&input_preview(&item.input))
                    )?;
                }
                if let Some(pending) = runtime.unconfirmed_input_reservation() {
                    writeln!(
                        self.diagnostics,
                        "Unconfirmed reservation: {} · {} · {}",
                        terminal_text(&pending.input.recovery_id),
                        terminal_text(&input_preview(&pending.input.input)),
                        terminal_text(&pending.reason)
                    )?;
                    if matches!(pending.source.as_ref(), Some(InputConsumption::Composer { version }) if self.composer_version > *version)
                    {
                        writeln!(
                            self.diagnostics,
                            "New composer edits are not saved while this reservation is unconfirmed."
                        )?;
                    }
                }
                if runtime.recovered_inputs().is_empty() {
                    writeln!(self.diagnostics, "Recovered inputs: none")?;
                } else {
                    writeln!(self.diagnostics, "Recovered inputs:")?;
                    for item in runtime.recovered_inputs() {
                        let state = match item.state {
                            RecoveredInputState::Rejected => "rejected",
                            RecoveredInputState::Pending => "pending",
                            RecoveredInputState::Unknown => "unknown; check before sending",
                        };
                        writeln!(
                            self.diagnostics,
                            "  {} · {} · {} · {} attachment(s)",
                            terminal_text(&item.recovery_id),
                            state,
                            terminal_text(&input_preview(&item.input)),
                            item.attachments.len()
                        )?;
                        if let Some(reason) = &item.reason {
                            writeln!(self.diagnostics, "    {}", terminal_text(reason))?;
                        }
                    }
                }
            }
            DraftCommand::Show(id) => {
                if let Some(pending) = runtime
                    .unconfirmed_input_reservation()
                    .filter(|pending| pending.input.recovery_id == id)
                {
                    write_recovered_input_details(
                        &mut *self.diagnostics,
                        &pending.input,
                        Some("reservation unconfirmed"),
                    )?;
                    writeln!(self.diagnostics, "  {}", terminal_text(&pending.reason))?;
                } else if let Some(item) = self
                    .unsubmitted
                    .as_ref()
                    .filter(|item| item.recovery_id == id)
                {
                    write_recovered_input_details(
                        &mut *self.diagnostics,
                        item,
                        Some("unsubmitted; not saved"),
                    )?;
                } else {
                    match runtime.resolve_recovered_input(&id) {
                        Ok(item) => {
                            write_recovered_input_details(&mut *self.diagnostics, item, None)?
                        }
                        Err(error) => writeln!(
                            self.diagnostics,
                            "Cannot select recovery item: {}",
                            terminal_text(&error.to_string())
                        )?,
                    }
                }
            }
            DraftCommand::Edit(id) => {
                if !self.recovery_edit_loaded {
                    writeln!(
                        self.diagnostics,
                        "Cannot edit recovered input until the existing recovery edit can be restored."
                    )?;
                    self.diagnostics.flush()?;
                    return Ok(OwnerAction::Ignore);
                }
                let item = match runtime.resolve_recovered_input(&id) {
                    Ok(item) => item.clone(),
                    Err(error) => {
                        writeln!(
                            self.diagnostics,
                            "Cannot select recovery item: {}",
                            terminal_text(&error.to_string())
                        )?;
                        self.diagnostics.flush()?;
                        return Ok(OwnerAction::Ignore);
                    }
                };
                if let Err(error) =
                    runtime.check_recovery_edit_available(&item.recovery_id, item.version)
                {
                    if item.state != RecoveredInputState::Rejected {
                        writeln!(
                            self.diagnostics,
                            "Only rejected inputs can be edited: {}",
                            terminal_text(&error.to_string())
                        )?;
                    } else {
                        writeln!(
                            self.diagnostics,
                            "Cannot edit recovered {}: {}",
                            terminal_text(&item.recovery_id),
                            terminal_text(&error.to_string())
                        )?;
                    }
                    if runtime
                        .unconfirmed_input_reservation()
                        .is_some_and(|pending| pending.input.recovery_id == item.recovery_id)
                    {
                        writeln!(
                            self.diagnostics,
                            "Use /retry to continue the original request or /draft cancel to cancel it."
                        )?;
                    }
                    self.diagnostics.flush()?;
                    return Ok(OwnerAction::Ignore);
                }
                writeln!(
                    self.diagnostics,
                    "Editing recovered {}. Enter a replacement line; /draft save or /draft cancel.",
                    terminal_text(&item.recovery_id)
                )?;
                writeln!(self.diagnostics, "{}", terminal_text(&item.input))?;
                for attachment in &item.attachments {
                    writeln!(
                        self.diagnostics,
                        "  attachment: {}",
                        terminal_text(&attachment.display_label())
                    )?;
                }
                self.recovery_edit = Some(RecoveryEditSnapshot {
                    recovery_id: item.recovery_id,
                    base_version: item.version,
                    edit_version: 0,
                    input: item.input,
                    attachments: item.attachments,
                });
                self.recovery_autosave.reset(0);
                self.sync_autosave_tick();
            }
            DraftCommand::Save => {
                if self.unsubmitted.is_some()
                    && self.unconfirmed_unsubmitted.is_some()
                    && self.report_unconfirmed_reservation(runtime)?
                {
                    return Ok(OwnerAction::Ignore);
                }
                if let Some(item) = &self.unsubmitted {
                    let id = item.recovery_id.clone();
                    if let Some(snapshot) = self.input_snapshot() {
                        match runtime.save_interactive_input_snapshot(&snapshot) {
                            Ok(()) => {
                                self.input_snapshot_saved(runtime)?;
                                self.last_input_failed = false;
                                writeln!(
                                    self.diagnostics,
                                    "Saved unsubmitted guidance {}. Returned to the original composer.",
                                    terminal_text(&id)
                                )?;
                                if let Some(prompt) = self.coding_child_prompt.as_ref().cloned() {
                                    self.render_coding_child_prompt(&prompt)?;
                                }
                            }
                            Err(error) => writeln!(
                                self.diagnostics,
                                "Could not save unsubmitted guidance {}: {}. The edit remains open.",
                                terminal_text(&id),
                                terminal_text(&error.to_string())
                            )?,
                        }
                    } else {
                        writeln!(
                            self.diagnostics,
                            "Cannot save unsubmitted guidance until the original composer can be restored."
                        )?;
                    }
                } else if let Some(edit) = &self.recovery_edit {
                    let version = edit.edit_version;
                    let id = edit.recovery_id.clone();
                    match runtime.edit_recovered_input(edit) {
                        Ok(saved) => {
                            writeln!(
                                self.diagnostics,
                                "Saved recovered {}. Returned to the original composer.",
                                terminal_text(&saved.recovery_id)
                            )?;
                            self.recovery_edit = None;
                            self.recovery_autosave.reset(0);
                            self.sync_autosave_tick();
                            if let Some(prompt) = self.coding_child_prompt.as_ref().cloned() {
                                self.render_coding_child_prompt(&prompt)?;
                            }
                        }
                        Err(error) => {
                            writeln!(
                                self.diagnostics,
                                "Could not save recovered {}: {}. The edit remains open.",
                                terminal_text(&id),
                                terminal_text(&error.to_string())
                            )?;
                            self.recovery_save_failed(version, &error)?;
                        }
                    }
                } else {
                    self.save_ordinary_composer(runtime)?;
                }
            }
            DraftCommand::Cancel => {
                if self.recovery_edit.is_none() && runtime.unconfirmed_input_reservation().is_some()
                {
                    match runtime.cancel_unconfirmed_input_reservation() {
                        Ok(Some(receipt)) => {
                            self.apply_reservation_receipt(&receipt);
                            self.last_input_failed = false;
                            writeln!(
                                self.diagnostics,
                                "Cancelled the input reservation; the input is retained in /draft list."
                            )?;
                        }
                        Ok(None) => {
                            self.unconfirmed_unsubmitted = None;
                            self.resume_composer_after_reservation();
                            self.last_input_failed = false;
                            writeln!(
                                self.diagnostics,
                                "Cancelled the unconfirmed reservation; the current input remains available."
                            )?;
                        }
                        Err(error) => {
                            self.last_input_failed = true;
                            writeln!(
                                self.diagnostics,
                                "Could not cancel the input reservation: {}",
                                terminal_text(&error.to_string())
                            )?;
                            self.report_unconfirmed_reservation(runtime)?;
                        }
                    }
                } else if self.recovery_edit.is_none()
                    && let Some(item) = &self.unsubmitted
                {
                    let id = item.recovery_id.clone();
                    match runtime.cancel_unsubmitted_input(item) {
                        Ok(()) => {
                            self.unsubmitted = None;
                            self.last_input_failed = false;
                            writeln!(
                                self.diagnostics,
                                "Cancelled unsubmitted guidance {}. Returned to the original composer.",
                                terminal_text(&id)
                            )?;
                            if let Some(prompt) = self.coding_child_prompt.as_ref().cloned() {
                                self.render_coding_child_prompt(&prompt)?;
                            }
                        }
                        Err(error) => writeln!(
                            self.diagnostics,
                            "Could not cancel unsubmitted guidance {}: {}. The edit remains open.",
                            terminal_text(&id),
                            terminal_text(&error.to_string())
                        )?,
                    }
                } else if let Some(edit) = &self.recovery_edit {
                    let id = edit.recovery_id.clone();
                    let version = edit.edit_version;
                    match runtime.cancel_recovery_edit(&id, edit.base_version) {
                        Ok(()) => {
                            self.recovery_edit = None;
                            self.recovery_autosave.reset(0);
                            self.sync_autosave_tick();
                            writeln!(
                                self.diagnostics,
                                "Cancelled editing recovered {}. Returned to the original composer.",
                                terminal_text(&id)
                            )?;
                            if let Some(prompt) = self.coding_child_prompt.as_ref().cloned() {
                                self.render_coding_child_prompt(&prompt)?;
                            }
                        }
                        Err(error) => {
                            writeln!(
                                self.diagnostics,
                                "Could not cancel editing recovered {}: {}. The edit remains open.",
                                terminal_text(&id),
                                terminal_text(&error.to_string())
                            )?;
                            self.recovery_save_failed(version, &error)?;
                        }
                    }
                } else {
                    writeln!(self.diagnostics, "No recovery edit is open.")?;
                }
            }
            DraftCommand::Clear => {
                let next_version = self
                    .composer_version
                    .checked_add(1)
                    .expect("composer version cannot be exhausted during a Session");
                let snapshot = InteractiveInputSnapshot {
                    composer: SessionInputDraft {
                        version: next_version,
                        input: String::new(),
                        attachments: Vec::new(),
                    },
                    recovery_edit: None,
                    unsubmitted: None,
                };
                match runtime.save_interactive_input_snapshot(&snapshot) {
                    Ok(()) => {
                        self.rejected_input = None;
                        self.attachments.clear();
                        self.composer_version = next_version;
                        self.input_draft_loaded = true;
                        self.shell_composer_input = None;
                        self.reset_composer_autosave();
                        writeln!(
                            self.diagnostics,
                            "Cleared retained input and attachments; nothing was sent."
                        )?;
                    }
                    Err(error) => self.problem(runtime, &input_draft_save_problem(&error))?,
                }
            }
            action @ (DraftCommand::Delete(_) | DraftCommand::Check(_) | DraftCommand::Send(_)) => {
                let id = match &action {
                    DraftCommand::Delete(id) | DraftCommand::Check(id) | DraftCommand::Send(id) => {
                        id
                    }
                    _ => unreachable!(),
                };
                let item = match runtime.resolve_recovered_input(id) {
                    Ok(item) => item.clone(),
                    Err(error) => {
                        writeln!(
                            self.diagnostics,
                            "Cannot select recovery item: {}",
                            terminal_text(&error.to_string())
                        )?;
                        self.diagnostics.flush()?;
                        return Ok(OwnerAction::Ignore);
                    }
                };
                match action {
                    DraftCommand::Delete(_) => {
                        if item.state != RecoveredInputState::Rejected {
                            writeln!(
                                self.diagnostics,
                                "Only rejected inputs can be deleted; check an unknown input or wait for the pending input."
                            )?;
                        } else {
                            match runtime.delete_recovered_input(&item.recovery_id, item.version) {
                                Ok(()) => writeln!(
                                    self.diagnostics,
                                    "Deleted recovered {}.",
                                    terminal_text(&item.recovery_id)
                                )?,
                                Err(error) => writeln!(
                                    self.diagnostics,
                                    "Could not delete recovered {}: {}",
                                    terminal_text(&item.recovery_id),
                                    terminal_text(&error.to_string())
                                )?,
                            }
                        }
                    }
                    DraftCommand::Check(_) => {
                        match runtime.check_recovered_input(&item.recovery_id, item.version) {
                            Ok(InputCheckOutcome::Accepted) => {
                                writeln!(self.diagnostics, "The original input was accepted.")?
                            }
                            Ok(InputCheckOutcome::Queued(_)) => {
                                self.sync_durable_queue(runtime)?;
                                self.queue_paused = true;
                                writeln!(
                                    self.diagnostics,
                                    "The original input was queued; see /queue."
                                )?;
                            }
                            Ok(InputCheckOutcome::Rejected(_)) => writeln!(
                                self.diagnostics,
                                "The original input was not accepted; it can now be edited or sent."
                            )?,
                            Ok(InputCheckOutcome::Unknown(_)) => writeln!(
                                self.diagnostics,
                                "The original input is still unconfirmed; it cannot be sent yet."
                            )?,
                            Err(error) => writeln!(
                                self.diagnostics,
                                "Could not check recovered {}: {}",
                                terminal_text(&item.recovery_id),
                                terminal_text(&error.to_string())
                            )?,
                        }
                    }
                    DraftCommand::Send(_) => {
                        if item.state != RecoveredInputState::Rejected {
                            writeln!(
                                self.diagnostics,
                                "Only rejected inputs can be sent; check an unknown input or wait for the pending input."
                            )?;
                        } else if !self.report_unconfirmed_reservation(runtime)? {
                            let source = Some(InputConsumption::Recovery {
                                recovery_id: item.recovery_id.clone(),
                                version: item.version,
                            });
                            if turn_in_progress(runtime) {
                                match runtime.enqueue_interactive_follow_up(
                                    item.input,
                                    item.attachments,
                                    false,
                                    source,
                                ) {
                                    Ok(EnqueueInputOutcome::Queued(_, receipt)) => {
                                        self.apply_reservation_receipt(&receipt);
                                        self.last_input_failed = false;
                                        self.sync_durable_queue(runtime)?;
                                        writeln!(
                                            self.diagnostics,
                                            "Queued recovered input as a new message. /queue to inspect."
                                        )?;
                                    }
                                    Ok(EnqueueInputOutcome::Recovered(recovered, receipt)) => {
                                        self.apply_reservation_receipt(&receipt);
                                        self.last_input_failed = true;
                                        let status =
                                            if recovered.state == RecoveredInputState::Unknown {
                                                "outcome is unknown"
                                            } else {
                                                "was not queued"
                                            };
                                        writeln!(
                                            self.diagnostics,
                                            "Recovered input {} {status}; see /draft list. {}",
                                            terminal_text(&recovered.recovery_id),
                                            terminal_text(
                                                recovered.reason.as_deref().unwrap_or("")
                                            )
                                        )?;
                                    }
                                    Ok(EnqueueInputOutcome::NotReserved(_)) => {
                                        self.last_input_failed = true;
                                        writeln!(
                                            self.diagnostics,
                                            "The recovered input was not reserved; it remains in /draft list."
                                        )?;
                                    }
                                    Err(error) => {
                                        self.last_input_failed = true;
                                        writeln!(
                                            self.diagnostics,
                                            "Could not queue recovered input: {}",
                                            terminal_text(&error.to_string())
                                        )?;
                                        self.report_unconfirmed_reservation(runtime)?;
                                    }
                                }
                            } else {
                                let command_id = runtime.new_interactive_command_id();
                                let turn_id = TurnId::new(format!("{}:turn", command_id.as_str()))
                                    .expect("generated command ID forms a Turn ID");
                                let command = RuntimeCommand::StartTurn {
                                    command_id: command_id.clone(),
                                    expected_revision: runtime.projection().revision(),
                                    turn_id: turn_id.clone(),
                                    input: item.input,
                                    attachments: item.attachments,
                                };
                                let receipt = match runtime
                                    .reserve_interactive_input(&command, source)
                                {
                                    Ok(crate::session::InputAdmissionOutcome::Reserved(
                                        receipt,
                                    )) => receipt,
                                    Ok(crate::session::InputAdmissionOutcome::NotReserved(_)) => {
                                        self.last_input_failed = true;
                                        writeln!(
                                            self.diagnostics,
                                            "The recovered input was not reserved; it remains in /draft list."
                                        )?;
                                        self.diagnostics.flush()?;
                                        return Ok(OwnerAction::Ignore);
                                    }
                                    Err(error) => {
                                        self.last_input_failed = true;
                                        writeln!(
                                            self.diagnostics,
                                            "Could not submit recovered input: {}",
                                            terminal_text(&error.to_string())
                                        )?;
                                        self.report_unconfirmed_reservation(runtime)?;
                                        self.diagnostics.flush()?;
                                        return Ok(OwnerAction::Ignore);
                                    }
                                };
                                return Ok(self.confirmed_interactive_command(
                                    runtime, command, receipt, false,
                                ));
                            }
                        }
                    }
                    _ => unreachable!(),
                }
            }
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn write_problem(&mut self, problem: &InterfaceProblem) -> io::Result<()> {
        if self.json {
            serde_json::to_writer(&mut *self.diagnostics, problem)?;
            self.diagnostics.write_all(b"\n")?;
        } else if self.interactive && chinese_ui() && problem.code == "cli.unknown_command" {
            writeln!(
                self.diagnostics,
                "codepursuit: cli.unknown_command 未知命令。用 /help 查看命令，或用 /help zh 快速上手。"
            )?;
        } else {
            writeln!(
                self.diagnostics,
                "codepursuit: {}: {}",
                terminal_text(&problem.code),
                terminal_text(&problem.message)
            )?;
            writeln!(
                self.diagnostics,
                "  {}",
                terminal_text(&problem.remediation)
            )?;
        }
        self.diagnostics.flush()
    }

    fn sync_durable_queue(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        sync_follow_ups(
            runtime,
            &mut self.follow_ups,
            &mut self.pending_queued_start,
        )
    }

    fn queue_guidance(&mut self, runtime: &mut SessionRuntime, input: String) -> io::Result<bool> {
        match runtime.enqueue_interactive_follow_up(input.clone(), Vec::new(), true, None) {
            Ok(crate::session::EnqueueInputOutcome::Queued(_, receipt)) => {
                self.apply_reservation_receipt(&receipt);
                self.unsubmitted = None;
                self.last_input_failed = false;
                self.sync_durable_queue(runtime)?;
                self.queue_paused = true;
                writeln!(
                    self.diagnostics,
                    "Guidance saved in paused /queue; use /queue to inspect and /queue send to submit explicitly."
                )?;
                self.diagnostics.flush()?;
                Ok(true)
            }
            Ok(crate::session::EnqueueInputOutcome::Recovered(item, receipt)) => {
                self.apply_reservation_receipt(&receipt);
                self.unsubmitted = None;
                self.last_input_failed = true;
                let status = if item.state == RecoveredInputState::Unknown {
                    "Guidance outcome is unknown"
                } else {
                    "Guidance could not be queued"
                };
                writeln!(
                    self.diagnostics,
                    "{status}; see /draft list for recovered {}. {}",
                    terminal_text(&item.recovery_id),
                    terminal_text(item.reason.as_deref().unwrap_or(""))
                )?;
                self.diagnostics.flush()?;
                Ok(false)
            }
            Ok(crate::session::EnqueueInputOutcome::NotReserved(item)) => {
                self.unsubmitted = Some(item);
                self.last_input_failed = true;
                writeln!(
                    self.diagnostics,
                    "Recovery capacity is full. Editing unsubmitted guidance; no request was sent."
                )?;
                self.diagnostics.flush()?;
                Ok(false)
            }
            Err(error) => {
                self.last_input_failed = true;
                self.remember_unconfirmed_guidance(runtime);
                writeln!(
                    self.diagnostics,
                    "Could not queue guidance: {}\n{}",
                    terminal_text(&error.to_string()),
                    terminal_text(&input)
                )?;
                self.report_unconfirmed_reservation(runtime)?;
                self.diagnostics.flush()?;
                Ok(false)
            }
        }
    }

    fn single_turn_human(&self) -> bool {
        self.one_turn && !self.json
    }

    fn active_provider_attempt_id(&self) -> Option<ModelAttemptId> {
        if self.json {
            return None;
        }
        let context = self
            .view
            .last_context
            .as_ref()
            .filter(|context| context.active)?;
        if context.kind == ContextDispatchKindView::Turn {
            self.view.runtime.turn.as_ref().filter(|turn| {
                turn.state == SnapshotTurnState::Active
                    && turn.pending_approvals.is_empty()
                    && turn.pending_interaction.is_none()
            })?;
            let attempt = self
                .view
                .current_attempt
                .as_ref()
                .filter(|attempt| attempt.outcome.is_none())?;
            if attempt.attempt_id != context.attempt_id || self.current_tool_execution() {
                return None;
            }
        }
        Some(context.attempt_id.clone())
    }

    fn sync_provider_activity(&mut self, now: Instant) {
        let Some(attempt_id) = self.active_provider_attempt_id() else {
            self.clear_provider_activity();
            return;
        };
        if self
            .provider_activity
            .as_ref()
            .is_none_or(|activity| activity.attempt_id != attempt_id)
        {
            self.provider_activity = Some(CliProviderActivity::new(attempt_id, now));
        }
        self.activity_tick_enabled
            .store(!self.reduced_motion, Ordering::Release);
    }

    fn clear_provider_activity(&mut self) {
        self.provider_activity = None;
        self.activity_tick_enabled.store(false, Ordering::Release);
    }

    fn provider_activity_status_line(&self, now: Instant) -> Option<String> {
        let activity = self.provider_activity.as_ref()?;
        let context = self
            .view
            .last_context
            .as_ref()
            .filter(|context| context.active && context.attempt_id == activity.attempt_id)?;
        let request = format_cli_duration(now.saturating_duration_since(activity.started_at));
        let phase = match context.kind {
            ContextDispatchKindView::Compaction => "compacting context",
            ContextDispatchKindView::Turn if activity.response_bytes == 0 => {
                "waiting for provider response"
            }
            ContextDispatchKindView::Turn => "response observed",
        };
        let mut line = format!("{phase} · request {request}");
        if activity.response_bytes > 0 {
            let quiet = format_cli_duration(now.saturating_duration_since(activity.quiet_since()));
            line.push_str(&format!(
                " · received {} bytes · quiet {quiet}",
                activity.response_bytes
            ));
        }
        Some(line)
    }

    fn activity_tick(&mut self, now: Instant) -> io::Result<()> {
        if self.live_line_open {
            return Ok(());
        }
        let should_report = self
            .provider_activity
            .as_ref()
            .is_some_and(|activity| activity.should_report_at(now));
        if !should_report {
            return Ok(());
        }
        let Some(line) = self.provider_activity_status_line(now) else {
            self.clear_provider_activity();
            return Ok(());
        };
        writeln!(self.diagnostics, "Working · {line}")?;
        self.diagnostics.flush()?;
        if let Some(activity) = self.provider_activity.as_mut() {
            activity.mark_reported(now);
        }
        Ok(())
    }

    fn finish_live_text(&mut self) -> io::Result<()> {
        if !self.live_line_open {
            return Ok(());
        }
        self.output.write_all(b"\n")?;
        self.live_line_open = false;
        self.output.flush()
    }

    fn live_assistant_is_durable(&self, previous_entries: usize) -> bool {
        if self.live_line_open || self.live_text.is_empty() {
            return false;
        }
        self.view
            .items
            .iter()
            .filter(|item| item.updated_at >= previous_entries as u64)
            .any(|item| {
                matches!(&item.content, ProductViewContent::Assistant { text, .. }
                    if self.is_live_assistant_item(item) && text == &self.live_text)
            })
    }

    fn is_live_assistant_item(&self, item: &ProductViewItem) -> bool {
        let ProductViewContent::Assistant { attempt_id, .. } = &item.content else {
            return false;
        };
        self.live_attempt.as_ref() == Some(attempt_id)
    }

    fn is_committed_final_assistant_item(&self, item: &ProductViewItem) -> bool {
        let Some(turn) = self.view.runtime.turn.as_ref() else {
            return false;
        };
        if turn.state != SnapshotTurnState::Committed {
            return false;
        }
        let ProductViewContent::Assistant {
            turn_id,
            attempt_id,
            assistant_item_id,
            ..
        } = &item.content
        else {
            return false;
        };
        turn_id == &turn.turn_id
            && !self
                .commentary
                .as_ref()
                .is_some_and(|(id, items)| id == attempt_id && items.contains(assistant_item_id))
            && self.view.current_attempt.as_ref().is_some_and(|attempt| {
                attempt.attempt_id == *attempt_id
                    && attempt.outcome == Some(ModelAttemptOutcomeView::Completed)
            })
    }

    fn live_text_needs_terminal_marker(&self) -> bool {
        let Some(attempt_id) = self.live_attempt.as_ref() else {
            return false;
        };
        if self.live_line_open || self.live_text.is_empty() {
            return false;
        }
        self.view
            .current_attempt
            .as_ref()
            .is_some_and(|attempt| &attempt.attempt_id == attempt_id && attempt.outcome.is_some())
    }

    fn clear_live_text(&mut self) {
        self.live_attempt = None;
        self.live_text.clear();
        self.live_line_open = false;
    }

    fn is_research_tool(&self, tool_call_id: &ToolCallId) -> bool {
        let Some(current_attempt) = self.view.current_attempt.as_ref() else {
            return false;
        };
        self.view
            .items
            .iter()
            .rev()
            .find_map(|item| {
                let ProductViewContent::Tool(tool) = &item.content else {
                    return None;
                };
                (tool.attempt_id == current_attempt.attempt_id
                    && tool.tool_call_id == *tool_call_id)
                    .then_some(tool.as_ref())
            })
            .is_some_and(crate::tool_output::is_research)
    }

    fn current_tool_execution(&self) -> bool {
        let Some(attempt) = self.view.current_attempt.as_ref() else {
            return false;
        };
        for item in self.view.items.iter().rev() {
            match &item.content {
                ProductViewContent::Tool(tool) if tool.attempt_id == attempt.attempt_id => {
                    if matches!(tool.state, ToolViewState::Prepared | ToolViewState::Running) {
                        return true;
                    }
                }
                ProductViewContent::Assistant { attempt_id, .. }
                | ProductViewContent::ToolRejected { attempt_id, .. }
                    if attempt_id == &attempt.attempt_id => {}
                _ => break,
            }
        }
        false
    }

    fn tasks_action(
        &mut self,
        runtime: &mut SessionRuntime,
        line: &str,
    ) -> io::Result<OwnerAction<()>> {
        let arguments = line.strip_prefix("/tasks").unwrap_or("").trim();
        let mut words = arguments.split_whitespace();
        let action = words.next();
        if action == Some("output") {
            render_task_output(runtime, self.diagnostics, words)?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        if action == Some("approve") {
            if let (Some(task_id), None) = (words.next(), words.next()) {
                return self.approval_action(runtime, approval::Command::Task(task_id));
            }
            writeln!(self.diagnostics, "Usage: /tasks approve TASK_ID")?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        if action == Some("wait") {
            let update = self.task_wait.start(runtime, arguments, Instant::now())?;
            self.present_task_wait_update(runtime, update)?;
            return Ok(OwnerAction::Ignore);
        }
        if arguments.is_empty() || arguments == "list" {
            let processes = runtime
                .background_process_tasks()
                .map_err(|error| io::Error::other(error.to_string()))?;
            let research = runtime
                .background_research_tasks()
                .map_err(|error| io::Error::other(error.to_string()))?;
            let coding = runtime
                .background_coding_tasks()
                .map_err(|error| io::Error::other(error.to_string()))?;
            if processes.is_empty() && research.is_empty() && coding.is_empty() {
                writeln!(self.diagnostics, "No owner-local background tasks.")?;
            } else {
                for task in processes {
                    writeln!(
                        self.diagnostics,
                        "{}  process  {}  command={}  cwd={}",
                        terminal_text(&task.task_id),
                        task.state.as_str(),
                        single_line_terminal_text(&task.program),
                        single_line_terminal_text(task.cwd.as_deref().unwrap_or(".")),
                    )?;
                }
                for task in research {
                    writeln!(
                        self.diagnostics,
                        "{}  research  {}  model={}",
                        terminal_text(&task.task_id),
                        task.state.as_str(),
                        terminal_text(&task.model),
                    )?;
                }
                for task in coding {
                    writeln!(
                        self.diagnostics,
                        "{}  coding  {}{}  child={}  model={}",
                        terminal_text(&task.spec.task_id),
                        task.state.as_str(),
                        if task.parent_acknowledged_at_milliseconds.is_some() {
                            " (acknowledged)"
                        } else {
                            ""
                        },
                        terminal_text(&task.spec.child_session_id),
                        terminal_text(&task.spec.model)
                    )?;
                }
            }
        } else if matches!(action, Some("release" | "acknowledge")) {
            writeln!(
                self.diagnostics,
                "{}",
                coding_task_action(runtime, arguments)?
            )?;
        } else if action == Some("stop") {
            let task_id = words.next().unwrap_or_default();
            if task_id.is_empty() || words.next().is_some() {
                writeln!(self.diagnostics, "Usage: /tasks stop TASK_ID")?;
            } else if task_id.starts_with("coding-task-") {
                match runtime.stop_background_coding_task(task_id) {
                    Ok(task) => writeln!(
                        self.diagnostics,
                        "{}  {}",
                        terminal_text(&task.spec.task_id),
                        task.state.as_str()
                    )?,
                    Err(crate::session::SessionRuntimeError::Storage(
                        codepursuit_storage::SqliteJournalError::BackgroundCodingTaskNotFound {
                            ..
                        },
                    )) => writeln!(
                        self.diagnostics,
                        "Unknown background task: {}",
                        terminal_text(task_id)
                    )?,
                    Err(error) => return Err(io::Error::other(error.to_string())),
                }
            } else if task_id.starts_with("research-task-") {
                match runtime.stop_background_research_task(task_id) {
                    Ok(task)
                        if task.state
                            == codepursuit_storage::BackgroundResearchTaskState::OutcomeUnknown =>
                    {
                        writeln!(
                            self.diagnostics,
                            "{}  state=outcome_unknown  settlement not confirmed",
                            task.task_id
                        )?
                    }
                    Ok(task) => writeln!(
                        self.diagnostics,
                        "{}  {}  settlement confirmed",
                        task.task_id,
                        task.state.as_str()
                    )?,
                    Err(crate::session::SessionRuntimeError::Storage(
                        codepursuit_storage::SqliteJournalError::BackgroundResearchTaskNotFound {
                            ..
                        },
                    )) => writeln!(self.diagnostics, "Unknown background task: {task_id}")?,
                    Err(error) => return Err(io::Error::other(error.to_string())),
                }
            } else {
                let was_live = runtime.has_live_background_process_task(task_id);
                match runtime.stop_background_process_task(task_id) {
                    Ok(task) if was_live => writeln!(
                        self.diagnostics,
                        "{}  {}  confirmed stop/reap",
                        task.task_id,
                        task.state.as_str()
                    )?,
                    Ok(task)
                        if task.state
                            == codepursuit_storage::BackgroundProcessTaskState::OutcomeUnknown =>
                    {
                        writeln!(
                            self.diagnostics,
                            "{}  state=outcome_unknown  stop/reap not confirmed",
                            task.task_id
                        )?
                    }
                    Ok(task) => writeln!(
                        self.diagnostics,
                        "{}  {}  already settled",
                        task.task_id,
                        task.state.as_str()
                    )?,
                    Err(crate::session::SessionRuntimeError::Storage(
                        codepursuit_storage::SqliteJournalError::BackgroundTaskNotFound { .. },
                    )) => writeln!(self.diagnostics, "Unknown background task: {task_id}")?,
                    Err(error) => return Err(io::Error::other(error.to_string())),
                }
            }
        } else if arguments.starts_with("coding-task-") {
            match runtime.background_coding_task_for_observation(arguments) {
                Ok(task) => {
                    writeln!(
                        self.diagnostics,
                        "Coding task {}",
                        terminal_text(&task.spec.task_id)
                    )?;
                    writeln!(self.diagnostics, "  state: {}", task.state.as_str())?;
                    if let Some(hint) = coding_recovery_hint(&task) {
                        writeln!(self.diagnostics, "  {hint}")?;
                    }
                    writeln!(
                        self.diagnostics,
                        "  child Session: {}",
                        terminal_text(&task.spec.child_session_id)
                    )?;
                    writeln!(
                        self.diagnostics,
                        "  task: {}",
                        terminal_text(&task.spec.task)
                    )?;
                    writeln!(
                        self.diagnostics,
                        "  acceptance: {}",
                        terminal_text(&task.spec.acceptance)
                    )?;
                    writeln!(
                        self.diagnostics,
                        "  model: {} · {}",
                        terminal_text(&task.spec.model),
                        terminal_text(
                            task.spec
                                .effort
                                .as_deref()
                                .unwrap_or("default (not selected)")
                        )
                    )?;
                    let role_source = runtime
                        .tool_output_store_handle()
                        .read_background_coding_task_intent(&task.spec.task_id)
                        .map_err(|error| error.to_string())
                        .and_then(|intent| {
                            serde_json::from_str::<serde_json::Value>(intent.normalized_arguments())
                                .map(|arguments| arguments.get("coding_role").cloned())
                                .map_err(|error| error.to_string())
                        });
                    match role_source {
                        Ok(Some(role)) => {
                            writeln!(
                                self.diagnostics,
                                "  coding role: {} ({})",
                                terminal_text(&role["name"].to_string()),
                                terminal_text(&role["source"].to_string())
                            )?;
                            writeln!(
                                self.diagnostics,
                                "  role attachment: {} · {}",
                                terminal_text(&role["attachment"]["path"].to_string()),
                                terminal_text(
                                    &role["attachment"]["blob"]["digest_sha256"].to_string()
                                )
                            )?;
                        }
                        Ok(None) => writeln!(self.diagnostics, "  coding role: none selected")?,
                        Err(error) => writeln!(
                            self.diagnostics,
                            "  coding role: unavailable ({})",
                            terminal_text(&error)
                        )?,
                    }
                    writeln!(
                        self.diagnostics,
                        "  source: attempt={} effect={}",
                        terminal_text(&task.spec.attempt_id),
                        terminal_text(&task.spec.effect_id)
                    )?;
                    let terminal = task
                        .terminal_json
                        .as_deref()
                        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok());
                    if let Some(terminal) = &terminal {
                        if let Some(summary) = terminal
                            .get("summary")
                            .or_else(|| terminal.get("reason"))
                            .and_then(serde_json::Value::as_str)
                        {
                            writeln!(self.diagnostics, "  result: {}", terminal_text(summary))?;
                        }
                        if let Some(requests) = terminal
                            .get("model_requests")
                            .and_then(serde_json::Value::as_u64)
                        {
                            writeln!(self.diagnostics, "  model requests: {requests}")?;
                        }
                        if let Some(calls) = terminal
                            .get("tool_calls")
                            .and_then(serde_json::Value::as_u64)
                        {
                            writeln!(self.diagnostics, "  tool calls: {calls}")?;
                        }
                    }
                    let usage_summary = match (task.terminal_json.as_ref(), terminal.as_ref()) {
                        (None, _) => "unavailable (task is not settled)".to_owned(),
                        (Some(_), Some(terminal)) => crate::review::review_usage_summary(
                            terminal.get("usage"),
                            terminal
                                .get("model_requests")
                                .and_then(serde_json::Value::as_u64),
                        ),
                        (Some(_), None) => {
                            "unavailable (settlement details could not be read)".to_owned()
                        }
                    };
                    writeln!(self.diagnostics, "  observed usage: {usage_summary}")?;
                }
                Err(crate::session::SessionRuntimeError::Storage(
                    codepursuit_storage::SqliteJournalError::BackgroundCodingTaskNotFound {
                        ..
                    },
                )) => writeln!(
                    self.diagnostics,
                    "Unknown background task: {}",
                    terminal_text(arguments)
                )?,
                Err(error) => return Err(io::Error::other(error.to_string())),
            }
        } else if arguments.starts_with("research-task-") {
            match runtime.background_research_task(arguments) {
                Ok(task) => {
                    writeln!(
                        self.diagnostics,
                        "Research task {}",
                        terminal_text(&task.task_id)
                    )?;
                    writeln!(self.diagnostics, "  state: {}", task.state.as_str())?;
                    writeln!(
                        self.diagnostics,
                        "  child Session: {}",
                        terminal_text(&task.child_session_id)
                    )?;
                    writeln!(
                        self.diagnostics,
                        "  objective: {}",
                        terminal_text(&task.objective)
                    )?;
                    writeln!(
                        self.diagnostics,
                        "  model: {}{}",
                        terminal_text(&task.model),
                        task.effort
                            .as_deref()
                            .map(|effort| format!(" · {effort}"))
                            .unwrap_or_default()
                    )?;
                    let terminal = task
                        .terminal_json
                        .as_deref()
                        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok());
                    if let Some(terminal) = &terminal {
                        if let Some(summary) =
                            terminal.get("summary").and_then(serde_json::Value::as_str)
                        {
                            writeln!(self.diagnostics, "  summary: {}", terminal_text(summary))?;
                        }
                        if let Some(requests) = terminal
                            .get("model_requests")
                            .and_then(serde_json::Value::as_u64)
                        {
                            writeln!(self.diagnostics, "  model requests: {requests}")?;
                        }
                        if let Some(calls) = terminal
                            .get("tool_calls")
                            .and_then(serde_json::Value::as_u64)
                        {
                            writeln!(self.diagnostics, "  tool calls: {calls}")?;
                        }
                    }
                    let usage_summary = match (task.terminal_json.as_ref(), terminal.as_ref()) {
                        (None, _) => "unavailable (task is not settled)".to_owned(),
                        (Some(_), Some(terminal)) => crate::review::review_usage_summary(
                            terminal.get("usage"),
                            terminal
                                .get("model_requests")
                                .and_then(serde_json::Value::as_u64),
                        ),
                        (Some(_), None) => {
                            "unavailable (settlement details could not be read)".to_owned()
                        }
                    };
                    writeln!(self.diagnostics, "  observed usage: {usage_summary}")?;
                }
                Err(crate::session::SessionRuntimeError::Storage(
                    codepursuit_storage::SqliteJournalError::BackgroundResearchTaskNotFound {
                        ..
                    },
                )) => writeln!(self.diagnostics, "Unknown background task: {arguments}")?,
                Err(error) => return Err(io::Error::other(error.to_string())),
            }
        } else {
            let task = runtime
                .background_process_tasks()
                .map_err(|error| io::Error::other(error.to_string()))?
                .into_iter()
                .find(|task| task.task_id == arguments);
            match task {
                Some(task) => {
                    writeln!(
                        self.diagnostics,
                        "Background process task {}",
                        terminal_text(&task.task_id)
                    )?;
                    writeln!(self.diagnostics, "  state: {}", task.state.as_str())?;
                    writeln!(
                        self.diagnostics,
                        "  command: {}",
                        terminal_text(&task.program)
                    )?;
                    writeln!(
                        self.diagnostics,
                        "  cwd: {}",
                        terminal_text(task.cwd.as_deref().unwrap_or("."))
                    )?;
                    let timeout = if task.timeout_ms == 0 {
                        "no automatic deadline".to_owned()
                    } else {
                        format!("{} ms", task.timeout_ms)
                    };
                    writeln!(self.diagnostics, "  timeout: {timeout}")?;
                    render_background_task_terminal(
                        self.diagnostics,
                        &task,
                        runtime.background_process_terminal_mode(&task.task_id),
                    )?;
                    writeln!(
                        self.diagnostics,
                        "  logs: /tasks output {} [stdout|stderr [OFFSET]]",
                        terminal_text(&task.task_id)
                    )?;
                }
                None => writeln!(self.diagnostics, "Unknown background task: {arguments}")?,
            }
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn present_task_wait_update(
        &mut self,
        runtime: &SessionRuntime,
        update: TaskWaitUpdate,
    ) -> io::Result<()> {
        self.sync_autosave_tick();
        if update.tasks_changed {
            self.state_changed(runtime, runtime.cursor())?;
        }
        if let Some(message) = update.message {
            let had_prompt = self.last_prompt.take().is_some();
            if had_prompt {
                writeln!(self.diagnostics)?;
            }
            writeln!(self.diagnostics, "{message}")?;
            self.diagnostics.flush()?;
            if had_prompt && self.interactive && !self.input_closed {
                self.prompt(runtime)?;
            }
        }
        Ok(())
    }

    fn configuration_action(
        &mut self,
        runtime: &SessionRuntime,
        line: &str,
    ) -> io::Result<OwnerAction<()>> {
        let arguments = line.split_whitespace().collect::<Vec<_>>();
        match arguments.as_slice() {
            ["/config"] | ["/config", "preview"] => {
                self.pending_configuration = None;
                let Some(display) = self.local_config_display.as_ref() else {
                    writeln!(
                        self.diagnostics,
                        "No configuration file is associated with this interface."
                    )?;
                    self.diagnostics.flush()?;
                    return Ok(OwnerAction::Ignore);
                };
                match ConfigurationCandidate::load(display, runtime) {
                    Ok(candidate) => {
                        writeln!(self.diagnostics, "{}", candidate.preview_text())?;
                        writeln!(
                            self.diagnostics,
                            "Configuration preview ready for Session {}. Use /config keep or /config new.",
                            terminal_text(runtime.projection().session_id().as_str())
                        )?;
                        self.pending_configuration = Some(candidate);
                    }
                    Err(error) => writeln!(
                        self.diagnostics,
                        "Configuration preview failed: {}",
                        terminal_text(&error)
                    )?,
                }
            }
            ["/config", "keep"] => {
                self.pending_configuration = None;
                writeln!(
                    self.diagnostics,
                    "Configuration preview discarded; continuing with Session {} and loaded settings.",
                    terminal_text(runtime.projection().session_id().as_str())
                )?;
            }
            ["/config", "new"] if !self.configuration_adoption => {
                writeln!(
                    self.diagnostics,
                    "Configuration adoption is unavailable in this embedded interface; use the configured CLI or TUI."
                )?;
            }
            ["/config", "new"] if self.pending_configuration.is_some() => {
                return Ok(OwnerAction::ApplyConfiguration);
            }
            ["/config", "new"] => {
                writeln!(self.diagnostics, "Run /config preview before /config new.")?;
            }
            _ => writeln!(self.diagnostics, "Usage: /config [preview|keep|new]")?,
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn line_action(
        &mut self,
        runtime: &mut SessionRuntime,
        mut line: Vec<u8>,
    ) -> io::Result<OwnerAction<()>> {
        // The LF ends the CLI input record; other bytes belong to the input.
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        let line = match String::from_utf8(line) {
            Ok(line) => line,
            Err(_) => {
                self.problem(
                    runtime,
                    &cli_problem("cli.invalid_utf8", "input is not valid UTF-8"),
                )?;
                return Ok(OwnerAction::Ignore);
            }
        };
        let editing = self.recovery_edit_active();
        let command = line.split_whitespace().next();
        let editing_command = editing
            && matches!(
                command,
                Some(
                    "/draft"
                        | "/attach"
                        | "/attach-lines"
                        | "/image"
                        | "/detach"
                        | "/material"
                        | "/exit"
                        | "/quit"
                        | "/new"
                        | "/config"
                        | "/resume"
                        | "/fork"
                        | "/queue"
                        | "/retry"
                        | "/template"
                )
            );
        let awaiting_response = !editing
            && (self.coding_child_prompt.is_some()
                || self.view.runtime.turn.as_ref().is_some_and(|turn| {
                    !turn.pending_approvals.is_empty() || turn.pending_interaction.is_some()
                }));
        let command_or_response = self.unsubmitted.is_some()
            || editing_command
            || awaiting_response
            || (!editing
                && (line.starts_with('/')
                    || line.starts_with('!')
                    || command == Some("/template")
                    || answer_command(&line).is_some()));
        if command_or_response && line.len() > MAX_INTERFACE_JSONL_BYTES {
            self.problem(
                runtime,
                &cli_problem("cli.input_too_large", "command or response exceeds 128 KiB"),
            )?;
            return Ok(OwnerAction::Ignore);
        }
        if !command_or_response && line.len() > MAX_CONTEXT_FRAGMENT_BYTES {
            return self.receive_material(runtime, &line);
        }
        if self.unsubmitted.is_some() && line.len() > MAX_CONTEXT_FRAGMENT_BYTES {
            self.problem(
                runtime,
                &cli_problem(
                    "cli.guidance_too_large",
                    "unsubmitted guidance exceeds the 64 KiB text limit",
                ),
            )?;
            return Ok(OwnerAction::Ignore);
        }
        // Preserve the existing CRLF command/ordinary-text handling. Long
        // material candidates have already retained all delivered bytes above.
        let line = line.trim_end_matches('\r').to_owned();
        if let Some(command) = approval::command(&line) {
            return self.approval_action(runtime, command);
        }
        self.approval_focus.code = None;
        if self.interactive
            && !self.json
            && let Some(query) = crate::input::search_query(&line)
        {
            runtime.update_product_view(&mut self.view);
            for result in crate::tui::search_lines(&self.view, query) {
                writeln!(self.diagnostics, "{result}")?;
            }
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        if !editing
            && !awaiting_response
            && let Some(command) = crate::owner::parse_session_name_command(&line)
        {
            return Ok(OwnerAction::RenameSession { command });
        }
        // This command must not become a pending answer or overwrite an open
        // recovery edit. /answer still explicitly submits its literal text.
        if let Some(value) = line.trim_start().strip_prefix("/plan")
            && value.starts_with(char::is_whitespace)
            && !matches!(crate::plan_implementation::parse(value), Ok(None))
        {
            return self.plan_action(runtime, line.trim_start());
        }
        if let Some(command) = crate::skill_template::command(&line) {
            return self.template_action(runtime, command);
        }
        if line.split_whitespace().next() == Some("/config") {
            return self.configuration_action(runtime, &line);
        }
        if line == "/retry"
            && self.recovery_edit.is_none()
            && runtime.unconfirmed_input_reservation().is_some()
        {
            return self.retry_unconfirmed_reservation(runtime);
        }
        if self.unsubmitted.is_some() {
            if let Some(command) = draft_command(&line) {
                return match command {
                    Ok(command) => self.draft_action(runtime, command),
                    Err(message) => {
                        writeln!(self.diagnostics, "{message}")?;
                        self.diagnostics.flush()?;
                        Ok(OwnerAction::Ignore)
                    }
                };
            }
            if let Some(command) = material_command(&line) {
                return match command {
                    Ok(command @ (MaterialCommand::List | MaterialCommand::Show(_))) => {
                        self.material_action(runtime, command)
                    }
                    Ok(command @ MaterialCommand::Delete(_)) => {
                        self.material_action(runtime, command)
                    }
                    Ok(
                        command @ (MaterialCommand::Replace { .. }
                        | MaterialCommand::Unselect { .. }),
                    ) => self.material_action(runtime, command),
                    Ok(_) => {
                        writeln!(
                            self.diagnostics,
                            "Save or cancel the unsubmitted guidance before changing the original composer."
                        )?;
                        self.diagnostics.flush()?;
                        Ok(OwnerAction::Ignore)
                    }
                    Err(message) => {
                        writeln!(self.diagnostics, "{message}")?;
                        self.diagnostics.flush()?;
                        Ok(OwnerAction::Ignore)
                    }
                };
            }
            if matches!(attachment_command(&line), Some(AttachmentCommand::List)) {
                return self.attachment_action(runtime, AttachmentCommand::List);
            }
            if let Some(command) = image::command(&line) {
                if matches!(&command, Ok(ImageCommand::Preview(_))) {
                    return self.image_action(runtime, command);
                }
                writeln!(
                    self.diagnostics,
                    "Save or cancel the unsubmitted guidance before changing the original composer."
                )?;
                self.diagnostics.flush()?;
                return Ok(OwnerAction::Ignore);
            }
            if line == "/retry" || is_skill_input(&line) || attachment_command(&line).is_some() {
                writeln!(
                    self.diagnostics,
                    "Save or cancel the unsubmitted guidance before changing the original composer."
                )?;
                self.diagnostics.flush()?;
                return Ok(OwnerAction::Ignore);
            }
            if !line.starts_with('/') {
                self.replace_unsubmitted_input(line);
                writeln!(
                    self.diagnostics,
                    "Unsubmitted guidance updated; use /steer to retry, /draft save, or /draft cancel."
                )?;
                self.diagnostics.flush()?;
                return Ok(OwnerAction::Ignore);
            }
        } else if editing {
            if let Some(command) = draft_command(&line) {
                return match command {
                    Ok(command) => self.draft_action(runtime, command),
                    Err(message) => {
                        writeln!(self.diagnostics, "{message}")?;
                        self.diagnostics.flush()?;
                        Ok(OwnerAction::Ignore)
                    }
                };
            }
            if let Some(command) = material_command(&line) {
                return self.parsed_material_action(runtime, command);
            }
            if let Some(command) = attachment_command(&line) {
                return self.attachment_action(runtime, command);
            }
            if let Some(command) = image::command(&line) {
                return self.image_action(runtime, command);
            }
            let navigation = matches!(
                line.as_str(),
                "/exit"
                    | "/quit"
                    | "/exit --without-saving"
                    | "/quit --without-saving"
                    | "/new"
                    | "/resume"
                    | "/fork"
            ) || line.starts_with("/resume ")
                || line.starts_with("/fork ");
            if !navigation {
                if line == "/retry" || line == "/queue" || line.starts_with("/queue ") {
                    writeln!(self.diagnostics, "Save or cancel the recovery edit first.")?;
                } else if let Some(edit) = &mut self.recovery_edit {
                    let changed = edit.input != line;
                    if changed {
                        edit.input = line;
                        edit.edit_version = edit
                            .edit_version
                            .checked_add(1)
                            .expect("recovery edit version cannot be exhausted during a Session");
                    }
                    writeln!(
                        self.diagnostics,
                        "Editing recovered {}: text updated; use /draft save or /draft cancel.",
                        terminal_text(&edit.recovery_id)
                    )?;
                    if changed {
                        self.observe_recovery_change();
                    }
                }
                self.diagnostics.flush()?;
                return Ok(OwnerAction::Ignore);
            }
        } else {
            if !(line.starts_with('!') && self.answerable_question().is_some())
                && let Some(action) = self.local_shell_submission(&line)?
            {
                return Ok(action);
            }
            if self.coding_child_prompt.is_some() {
                if line == "/tasks" || line.starts_with("/tasks ") {
                    return self.tasks_action(runtime, &line);
                }
                if !matches!(
                    line.as_str(),
                    "/help" | "/draft list" | "/interrupt" | "/exit" | "/quit"
                ) {
                    return self.keep_approval_input(runtime, line);
                }
            }
            let approval_pending = self
                .view
                .runtime
                .turn
                .as_ref()
                .is_some_and(|turn| !turn.pending_approvals.is_empty());
            if !approval_pending && let Some(command) = answer_command(&line) {
                let question = self.answerable_question().cloned();
                return self.answer_command_action(runtime, question.as_ref(), command);
            }
        }
        if let Some(command) = draft_command(&line) {
            return match command {
                Ok(command) => self.draft_action(runtime, command),
                Err(message) => {
                    writeln!(self.diagnostics, "{message}")?;
                    self.diagnostics.flush()?;
                    Ok(OwnerAction::Ignore)
                }
            };
        }
        if let Some(command) = partial::command(&line) {
            runtime.update_product_view(&mut self.view);
            match command {
                Ok(partial::PartialCommand::List) => {
                    writeln!(self.diagnostics, "{}", partial::list(&self.view))?;
                }
                Ok(partial::PartialCommand::Show {
                    attempt_id,
                    assistant_item_id,
                    offset,
                }) => {
                    match partial::show(
                        runtime,
                        &self.view,
                        &attempt_id,
                        &assistant_item_id,
                        offset,
                    ) {
                        Ok(page) => writeln!(self.diagnostics, "{page}")?,
                        Err(error) => writeln!(
                            self.diagnostics,
                            "Could not read observation: {}",
                            terminal_text(&error)
                        )?,
                    }
                }
                Ok(partial::PartialCommand::Continue {
                    attempt_id,
                    instruction,
                }) => {
                    if self.unsubmitted.is_some()
                        || self.view.runtime.turn.as_ref().is_some_and(|turn| {
                            !turn.pending_approvals.is_empty() || turn.pending_interaction.is_some()
                        })
                    {
                        writeln!(
                            self.diagnostics,
                            "Resolve the pending input before continuing an observation."
                        )?;
                    } else {
                        match partial::continuation(runtime, &self.view, &attempt_id, &instruction)
                        {
                            Ok(input) => {
                                return self.semantic_input(
                                    runtime,
                                    input,
                                    self.input_echoes_to_diagnostics,
                                );
                            }
                            Err(error) => writeln!(
                                self.diagnostics,
                                "Could not continue observation: {}",
                                terminal_text(&error)
                            )?,
                        }
                    }
                }
                Err(message) => writeln!(self.diagnostics, "{message}")?,
            }
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        match crate::goal_command::parse(&line) {
            Ok(Some(command)) => return self.goal_action(runtime, command),
            Err(message) => {
                self.problem(runtime, &cli_problem("cli.invalid_goal_command", &message))?;
                return Ok(OwnerAction::Ignore);
            }
            Ok(None) => {}
        }
        if line == "/tasks" || line.starts_with("/tasks ") {
            return self.tasks_action(runtime, &line);
        }
        let setting_discovery = match line.trim() {
            "/effort" if crate::model_settings::anthropic_directory_needs_discovery(runtime) => {
                Some(crate::model_settings::DiscoveryMenu::Effort)
            }
            "/thinking" if crate::model_settings::anthropic_directory_needs_discovery(runtime) => {
                Some(crate::model_settings::DiscoveryMenu::Thinking)
            }
            _ => None,
        };
        if let Some(menu) = setting_discovery {
            self.pending_model_discovery = Some(menu);
            return Ok(OwnerAction::ListModels);
        }
        if let Some((title, text)) = crate::input::quick_help(&line) {
            writeln!(self.diagnostics, "{title}\n{text}")?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        if let Some(command) = crate::model_settings::command(&line, runtime) {
            match command {
                Ok(crate::model_settings::ModelCommand::Select(action)) => {
                    let action = match action {
                        OwnerAction::SelectModel {
                            model,
                            effort,
                            anthropic_thinking,
                            gemini_thinking,
                            limits,
                            limits_observed,
                        } => {
                            let catalog_model = if limits_observed {
                                None
                            } else {
                                runtime.model_directory_model(&model)
                            };
                            let limits_observed = limits_observed || catalog_model.is_some();
                            let limits = limits.or_else(|| {
                                catalog_model.and_then(|item| {
                                    crate::model_settings::model_limits(item).ok().flatten()
                                })
                            });
                            OwnerAction::SelectModel {
                                model,
                                effort,
                                anthropic_thinking,
                                gemini_thinking,
                                limits,
                                limits_observed,
                            }
                        }
                        action => action,
                    };
                    if turn_in_progress(runtime)
                        && matches!(
                            &action,
                            OwnerAction::SelectModel { .. } | OwnerAction::SelectLanguage { .. }
                        )
                    {
                        writeln!(
                            self.diagnostics,
                            "Finish or interrupt the active Turn before changing model, effort, thinking, or reply language."
                        )?;
                        self.diagnostics.flush()?;
                        return Ok(OwnerAction::Ignore);
                    }
                    return Ok(action);
                }
                Ok(crate::model_settings::ModelCommand::Show(text)) => {
                    writeln!(self.diagnostics, "{}", terminal_text(&text))?;
                    self.diagnostics.flush()?;
                }
                Err(error) => {
                    let error = crate::input::model_command_error(&line, error);
                    self.problem(runtime, &cli_problem("cli.model_settings", &error))?;
                }
            }
            return Ok(OwnerAction::Ignore);
        }
        if line == "/permissions" || line.starts_with("/permissions ") {
            return self.permission_action(runtime, &line);
        }
        if line == "/plan" || line.starts_with("/plan ") {
            return self.plan_action(runtime, &line);
        }
        if line == "/checkpoint" || line.starts_with("/checkpoint ") {
            if line != "/checkpoint" {
                self.problem(
                    runtime,
                    &cli_problem("cli.invalid_checkpoint_command", "Usage: /checkpoint"),
                )?;
                return Ok(OwnerAction::Ignore);
            }
            return Ok(OwnerAction::Checkpoint {
                checkpoint_id: generated_checkpoint_id(runtime),
            });
        }
        if line == "/rewind" || line.starts_with("/rewind ") {
            return match parse_rewind_command(&line) {
                Ok(RewindRequest::Preview { checkpoint_id }) => {
                    Ok(OwnerAction::RewindPreview { checkpoint_id })
                }
                Ok(RewindRequest::Apply { checkpoint_id }) => {
                    Ok(OwnerAction::RewindApply { checkpoint_id })
                }
                Err(message) => {
                    self.problem(
                        runtime,
                        &cli_problem("cli.invalid_rewind_command", &message),
                    )?;
                    Ok(OwnerAction::Ignore)
                }
            };
        }
        if line == "/new" {
            return Ok(OwnerAction::SwitchSession {
                destination: SessionDestination::New,
            });
        }
        if line.split_whitespace().next() == Some("/fork") {
            return self.fork_action(runtime, &line);
        }
        if line == "/steer" || line.starts_with("/steer ") {
            if self.report_unconfirmed_reservation(runtime)? {
                return Ok(OwnerAction::Ignore);
            }
            let supplied = line.strip_prefix("/steer").unwrap_or("").trim();
            let input = if supplied.is_empty() {
                self.unsubmitted
                    .as_ref()
                    .map(|item| item.input.clone())
                    .unwrap_or_default()
            } else {
                supplied.to_owned()
            };
            if input.is_empty() {
                self.problem(
                    runtime,
                    &cli_problem("cli.steer_empty", "Usage: /steer TEXT"),
                )?;
                return Ok(OwnerAction::Ignore);
            }
            if self.unsubmitted.is_some() {
                self.replace_unsubmitted_input(input.clone());
            }
            if !self.attachments.is_empty() {
                writeln!(
                    self.diagnostics,
                    "Guidance uses only this text; the original composer and its attachments remain available for a new message."
                )?;
            }
            let Some(turn_id) = runtime
                .projection()
                .current_turn()
                .filter(|turn| {
                    turn.lifecycle() == codepursuit_core::TurnLifecycle::Active && !turn.is_review()
                })
                .map(|turn| turn.id().clone())
            else {
                self.queue_guidance(runtime, input)?;
                return Ok(OwnerAction::Ignore);
            };
            if runtime.has_pending_turn_guidance() {
                self.queue_guidance(runtime, input.clone())?;
                return Ok(OwnerAction::Ignore);
            }
            let command = RuntimeCommand::SteerTurn {
                command_id: runtime.new_interactive_command_id(),
                expected_revision: runtime.projection().revision(),
                turn_id,
                input,
            };
            let receipt = match runtime.reserve_interactive_input(&command, None) {
                Ok(crate::session::InputAdmissionOutcome::Reserved(receipt)) => {
                    self.unsubmitted = None;
                    receipt
                }
                Ok(crate::session::InputAdmissionOutcome::NotReserved(candidate)) => {
                    self.unsubmitted = Some(candidate);
                    self.last_input_failed = true;
                    writeln!(
                        self.diagnostics,
                        "Recovery capacity is full. Editing unsubmitted guidance; no request was sent."
                    )?;
                    self.diagnostics.flush()?;
                    return Ok(OwnerAction::Ignore);
                }
                Err(error) => {
                    self.last_input_failed = true;
                    self.remember_unconfirmed_guidance(runtime);
                    writeln!(
                        self.diagnostics,
                        "Could not submit guidance: {}",
                        terminal_text(&error.to_string())
                    )?;
                    self.report_unconfirmed_reservation(runtime)?;
                    self.diagnostics.flush()?;
                    return Ok(OwnerAction::Ignore);
                }
            };
            return Ok(self.confirmed_interactive_command(runtime, command, receipt, false));
        }
        if line == "/resume" {
            match runtime.session_catalog() {
                Ok(sessions) => {
                    for session in sessions {
                        writeln!(
                            self.diagnostics,
                            "{}  {}",
                            terminal_text(session.session_id().as_str()),
                            crate::session_picker::session_description(&session)
                        )?;
                    }
                    writeln!(self.diagnostics, "Use /resume SESSION_ID to switch tasks.")?;
                    self.diagnostics.flush()?;
                }
                Err(error) => self.problem(runtime, &crate::owner::session_problem(&error))?,
            }
            return Ok(OwnerAction::Ignore);
        }
        if let Some(id) = line.strip_prefix("/resume ") {
            return match SessionId::new(id.trim()) {
                Ok(session_id) => Ok(OwnerAction::SwitchSession {
                    destination: SessionDestination::Existing(session_id),
                }),
                Err(error) => {
                    self.problem(
                        runtime,
                        &cli_problem("cli.invalid_session_id", &error.to_string()),
                    )?;
                    Ok(OwnerAction::Ignore)
                }
            };
        }
        if let Some(focus) = compact_focus(&line) {
            return Ok(OwnerAction::Compact {
                command_id: command_id(runtime, "compact"),
                focus,
                cursor: runtime.cursor(),
                metadata: (),
            });
        }
        if let Some(command) = attachment_command(&line) {
            let waiting_for_user_action = self.view.runtime.turn.as_ref().is_some_and(|turn| {
                !turn.pending_approvals.is_empty() || turn.pending_interaction.is_some()
            });
            if !waiting_for_user_action {
                return self.attachment_action(runtime, command);
            }
        }
        if let Some(command) = image::command(&line) {
            let waiting_for_user_action = self.view.runtime.turn.as_ref().is_some_and(|turn| {
                !turn.pending_approvals.is_empty() || turn.pending_interaction.is_some()
            });
            if !waiting_for_user_action {
                return self.image_action(runtime, command);
            }
        }
        if let Some(command) = material_command(&line) {
            let waiting_for_user_action = self.view.runtime.turn.as_ref().is_some_and(|turn| {
                !turn.pending_approvals.is_empty() || turn.pending_interaction.is_some()
            });
            if !waiting_for_user_action {
                return self.parsed_material_action(runtime, command);
            }
        }
        match line.as_str() {
            "/exit --without-saving" | "/quit --without-saving" => {
                if runtime.pending_input_material().is_some() {
                    writeln!(
                        self.diagnostics,
                        "A material is still unsaved. Use /exit to retry saving, or /material delete ID to discard the pending candidate."
                    )?;
                    self.diagnostics.flush()?;
                    return Ok(OwnerAction::Ignore);
                }
                self.cancel_changes_worker();
                self.skip_input_draft_saving = true;
                writeln!(
                    self.diagnostics,
                    "Closing without saving; a previously saved Session draft may remain."
                )?;
                self.diagnostics.flush()?;
                if turn_in_progress(runtime) {
                    self.interrupt(runtime, true)
                } else {
                    self.exit = Some(RunExit::Success);
                    Ok(OwnerAction::ExitWithoutSaving)
                }
            }
            "/exit" | "/quit" => {
                self.cancel_changes_worker();
                if turn_in_progress(runtime) {
                    self.interrupt(runtime, true)
                } else {
                    self.exit = Some(RunExit::Success);
                    Ok(OwnerAction::Exit)
                }
            }
            "/interrupt" => self.interrupt(runtime, false),
            "/retry" => {
                if turn_in_progress(runtime) {
                    self.problem(runtime, &crate::owner::command_in_progress_problem())?;
                    return Ok(OwnerAction::Ignore);
                }
                match self.rejected_input.clone() {
                    Some(_) => self.submit_composer(runtime, false),
                    None => {
                        writeln!(
                            self.diagnostics,
                            "No unaccepted input to resend. To continue a failed Turn, send a new question."
                        )?;
                        self.diagnostics.flush()?;
                        Ok(OwnerAction::Ignore)
                    }
                }
            }
            "/queue" => {
                self.render_queue()?;
                Ok(OwnerAction::Ignore)
            }
            "/queue clear" => {
                match runtime.clear_follow_up_queue() {
                    Ok(cleared) => {
                        self.follow_ups.clear();
                        self.queue_paused = false;
                        writeln!(self.diagnostics, "Discarded {cleared} queued follow-ups.")?;
                    }
                    Err(error) => {
                        if error.is_follow_up_queue_outcome_unknown() {
                            for submission in &mut self.follow_ups {
                                submission.blocked = true;
                            }
                        }
                        self.queue_paused = true;
                        writeln!(
                            self.diagnostics,
                            "Could not clear the durable queue ({}); it remains paused.",
                            terminal_text(&error.to_string())
                        )?;
                        self.diagnostics.flush()?;
                        return Ok(OwnerAction::Ignore);
                    }
                }
                self.diagnostics.flush()?;
                Ok(OwnerAction::Ignore)
            }
            "/queue recall" => self.recall_queued_follow_up(runtime),
            "/queue send" => {
                if self.report_unconfirmed_reservation(runtime)? {
                    return Ok(OwnerAction::Ignore);
                }
                if turn_in_progress(runtime) {
                    writeln!(
                        self.diagnostics,
                        "Finish or interrupt the current Turn before resuming the queue."
                    )?;
                    self.diagnostics.flush()?;
                    return Ok(OwnerAction::Ignore);
                }
                self.queue_paused = false;
                Ok(if let Some(submission) = self.follow_ups.front().cloned() {
                    if submission.blocked {
                        self.queue_paused = true;
                        writeln!(
                            self.diagnostics,
                            "Cannot send this follow-up until its durable save outcome is checked; reopen the Session or inspect /queue again."
                        )?;
                        self.diagnostics.flush()?;
                        OwnerAction::Ignore
                    } else {
                        self.start_queued_submission(runtime, submission)
                    }
                } else {
                    self.render_queue()?;
                    OwnerAction::Ignore
                })
            }
            command if command.starts_with("/queue ") => {
                let parts = command.split_whitespace().collect::<Vec<_>>();
                match parts.as_slice() {
                    ["/queue", "show", id] => self.show_queued_follow_up(runtime, id),
                    ["/queue", "recall", id] => {
                        self.queue_item_action(runtime, Some(id), QueueItemOperation::Recall)
                    }
                    ["/queue", "first", id] => {
                        self.queue_item_action(runtime, Some(id), QueueItemOperation::First)
                    }
                    ["/queue", "delete", id] => {
                        self.queue_item_action(runtime, Some(id), QueueItemOperation::Delete)
                    }
                    _ => {
                        writeln!(
                            self.diagnostics,
                            "Usage: /queue [show ID | recall [ID] | delete ID | first ID | send | clear]"
                        )?;
                        self.diagnostics.flush()?;
                        Ok(OwnerAction::Ignore)
                    }
                }
            }
            "/lsp" => {
                render_service_status_lines(&mut *self.diagnostics, &runtime.lsp_status())?;
                Ok(OwnerAction::Ignore)
            }
            "/hooks" => {
                render_service_status_lines(&mut *self.diagnostics, &runtime.hook_status())?;
                Ok(OwnerAction::Ignore)
            }
            "/mcp" => {
                self.render_mcp_status(runtime)?;
                Ok(OwnerAction::Ignore)
            }
            "/mcp reload" => match self.local_config_display.as_ref() {
                Some(config) => Ok(OwnerAction::McpReload {
                    config_path: config.config_path.clone(),
                }),
                None => {
                    self.problem(
                        runtime,
                        &cli_problem(
                            "cli.mcp_reload_config_missing",
                            "/mcp reload requires the config path selected for this Session",
                        ),
                    )?;
                    Ok(OwnerAction::Ignore)
                }
            },
            "/status" => {
                runtime.update_product_view(&mut self.view);
                if !self.json {
                    self.render_runtime_status(runtime)?;
                    self.render_model_usage_status(runtime)?;
                }
                Ok(OwnerAction::Ignore)
            }
            command if command == "/tools" || command.starts_with("/tools ") => {
                self.tools_action(runtime, command)
            }
            "/help" => {
                if chinese_ui() {
                    writeln!(
                        self.diagnostics,
                        "常用命令\n  /help zh 中文快速上手 · /help en 英文快速上手\n  /search 搜索词 查找已保存内容 · /tools 序号 回读结果\n  /approval 核对审批 · /draft list 查看保留输入 · /resume 恢复会话\n  /language 设置回复语言 · /exit 保存草稿并退出\n\n完整命令和参数"
                    )?;
                }
                writeln!(
                    self.diagnostics,
                    "/help zh 中文快速上手 · /help en Quick start
Commands: /new  /rename [NAME | --clear]  /resume [SESSION_ID]
  /config [preview|keep|new]  /fork [--from [N]]
  /checkpoint  /rewind [--to CHECKPOINT] [--apply]

Model and permissions
  /model [ID | --public-history ID | -- ID]  /effort [LEVEL | default]
  /thinking [default | adaptive | enabled N | level EXACT | budget INTEGER]
  /language [auto|zh|en|ja|ko|es|fr|de|pt]
  /permissions [ask|auto|full|rules|revoke <id|all>]
  /plan [on|off|status|implement]

Work in progress
  /compact [focus]  /steer TEXT  /answer TEXT  /approval [cancel]
  /status  /tools [N [stdout|stderr [OFFSET]]]
  /search TEXT finds recent matching lines in saved messages and Tool details.
  Use /tools N to reread a result or rejection.
  Set CODEPURSUIT_REDUCED_MOTION=1 at startup to skip response previews.
  /mcp [reload]  /lsp  /hooks
  /interrupt  /retry
  /draft [list | show ID | edit ID | save | cancel |
          delete ID | send ID | check ID | clear]
  /queue [show ID | recall [ID] | delete ID | first ID | send | clear]

Files and instructions
  /attach [path]  /attach-lines <start>:<end> <path>
  /image preview N | transform N [--crop X Y W H] [--fit W H] | reset N
  /detach path  /help  /skills  /skill NAME TASK
  /template NAME [ARGUMENTS]  ·  add --preview before NAME to keep the current draft
  /coding-role NAME TASK  /exit [--without-saving]

Check edits
  /changes [--workspace <id>] [--staged | --base <ref>]
           [--path <workspace-file>]
  /changes --history [--workspace <id>] --path <workspace-file>
  /changes --check-files [ATTEMPT_ID EFFECT_ID | --list]
  /review [--workspace <id>] [--staged | --uncommitted | --base <ref>
          | --commit <ref> | --branch <head> (--base <ref> | --merge-base <ref>)]
          [--path <path>] [focus]"
                )?;
                writeln!(
                    self.diagnostics,
                    "Continue a commit or branch review using its result's child ID, for example: /review --continue <child-id> inspect the unread patch ranges"
                )?;
                writeln!(
                    self.diagnostics,
                    "Continuation keeps the original workspace, path selection, and comparison. For large --uncommitted reviews, use the displayed --continue command to read missing and changed ranges."
                )?;
                writeln!(
                    self.diagnostics,
                    "Recheck fixes in a local review: /review --recheck CHILD_ID [FOCUS]"
                )?;
                writeln!(
                    self.diagnostics,
                    "Check a saved branch review against its current refs locally: /review --status CHILD_ID"
                )?;
                writeln!(
                    self.diagnostics,
                    "Recheck uses the original paths and current worktree or index; --base keeps the pinned base. The child retains earlier findings and records newly read evidence."
                )?;
                writeln!(
                    self.diagnostics,
                    "For staged reviews, live Workspace reads are context; the index diff is the review target."
                )?;
                writeln!(
                    self.diagnostics,
                    "! <command> runs a local shell Turn; pending attachments must be detached first."
                )?;
                writeln!(
                    self.diagnostics,
                    "While a question is pending, ! text is an answer. Use /answer TEXT to send slash commands as literal answer text; /interrupt stops the Turn and its supervised background tasks."
                )?;
                writeln!(
                    self.diagnostics,
                    "Use /approval to review the pending action and its scope. Enter the displayed /CODE command to allow or deny it. /approval cancel leaves it pending. Plain text stays unsent. Use /draft list or /queue to find it."
                )?;
                writeln!(
                    self.diagnostics,
                    "Use /tasks approve TASK_ID to review a background coding request, then enter the displayed /CODE command."
                )?;
                writeln!(
                    self.diagnostics,
                    "/template --preview NAME [ARGUMENTS] shows the expansion and Session tools. Omit --preview to replace the draft. Use /retry when idle to send, type a replacement, or /draft clear."
                )?;
                writeln!(
                    self.diagnostics,
                    "Materials: /material [list | add PATH | show ID | select ID RANGE | select ID none | replace ID INDEX RANGE | unselect ID INDEX | delete ID]. Ranges are START:END lines or bytes:START:END; select adds ranges, none clears that material."
                )?;
                writeln!(
                    self.diagnostics,
                    "Images: /image preview N shows PNG pixels; /image transform N uses --crop X Y W H and/or --fit W H, starting from the original; /image reset N restores the retained original. N is the number shown by /attach."
                )?;
                writeln!(
                    self.diagnostics,
                    "Unfinished provider output: /partial [list | show ATTEMPT ITEM [OFFSET] | continue ATTEMPT [instruction]]."
                )?;
                writeln!(
                    self.diagnostics,
                    "Permission modes: ask prompts for non-default requests; auto reviews eligible Host/web requests; full permits authorized intents without prompting and defaults processes to Guarded Host. /permissions rules lists exact-call rules; /permissions revoke <id|all> removes them."
                )?;
                writeln!(
                    self.diagnostics,
                    "Use /plan on or /plan off to change mode, and /plan status to inspect it. Choose an answer with /plan list and /plan show N. /plan implement [N] prepares an editable draft in Build without sending."
                )?;
                writeln!(
                    self.diagnostics,
                    "Session Goal: /goal set [--tokens N] OBJECTIVE starts a user-defined Goal; /goal pause, resume, clear, and budget N|none control it; /goal status shows provider-reported token usage and unknown requests."
                )?;
                writeln!(
                    self.diagnostics,
                    "The budget is a soft gate on later Provider sends; in-flight requests may exceed it and previously authorized Tools can finish."
                )?;
                writeln!(
                    self.diagnostics,
                    "Use /language with a code or name, such as /language zh or /language English. Only replies change."
                )?;
                writeln!(
                    self.diagnostics,
                    "
Background tasks
  /tasks                       List IDs, state, command and directory
  /tasks ID                    Check one task and its exit code
  /tasks output ID stderr      Read errors (use stdout for normal output)
  /tasks wait ID [WAIT_MS]     Check progress for up to 30 seconds
  /tasks stop ID               Stop only the named task

Continue working
  Enter sends one line. For multiple lines, attach a file with /attach PATH.
  /interrupt stops this turn and all supervised tasks in this session.
  /changes shows edits and checks.
  /resume lists sessions. Use /resume SESSION_ID to continue one.
  /new starts a session. /exit saves drafts and stops supervised tasks."
                )?;
                self.diagnostics.flush()?;
                Ok(OwnerAction::Ignore)
            }
            "/skills" => self.skills_action(runtime),
            command
                if command == "/changes"
                    || command.starts_with("/changes ")
                    || file_check_command(command).is_some() =>
            {
                self.changes_action(runtime, command)
            }
            command if command == "/review" || command.starts_with("/review ") => {
                self.review_action(runtime, command)
            }
            command if is_skill_input(command) => {
                self.semantic_input(runtime, line, self.input_echoes_to_diagnostics)
            }
            command if command.starts_with('/') => {
                if self
                    .view
                    .runtime
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.pending_interaction.is_some())
                {
                    return self.semantic_input(runtime, line, self.input_echoes_to_diagnostics);
                }
                self.problem(
                    runtime,
                    &cli_problem("cli.unknown_command", "unknown interactive command"),
                )?;
                Ok(OwnerAction::Ignore)
            }
            _ => self.semantic_input(runtime, line, self.input_echoes_to_diagnostics),
        }
    }

    fn template_action(
        &mut self,
        runtime: &SessionRuntime,
        command: Result<crate::skill_template::TemplateCommand<'_>, String>,
    ) -> io::Result<OwnerAction<()>> {
        if self.unsubmitted.is_some() || self.recovery_edit.is_some() {
            writeln!(
                self.diagnostics,
                "Save or cancel the current input edit before preparing a template."
            )?;
        } else if self.coding_child_prompt.is_some()
            || self.view.runtime.turn.as_ref().is_some_and(|turn| {
                !turn.pending_approvals.is_empty() || turn.pending_interaction.is_some()
            })
        {
            writeln!(
                self.diagnostics,
                "Resolve the pending approval or question before preparing a template."
            )?;
        } else if self.report_unconfirmed_reservation(runtime)? {
            return Ok(OwnerAction::Ignore);
        } else if runtime.pending_input_material().is_some() {
            writeln!(
                self.diagnostics,
                "Save or discard the pending material before preparing a template."
            )?;
        } else {
            match command.and_then(|command| crate::skill_template::prepare(runtime, command)) {
                Ok(prepared) if prepared.preview_only => {
                    writeln!(self.diagnostics, "{}", terminal_text(&prepared.preview()))?;
                }
                Ok(prepared) => {
                    let changed = self.shell_composer_input.take().is_some()
                        || self.rejected_input.as_deref() != Some(prepared.input.as_str());
                    if changed {
                        self.rejected_input = Some(prepared.input.clone());
                        self.advance_composer_version();
                        self.observe_composer_change();
                    }
                    writeln!(self.diagnostics, "{}", terminal_text(&prepared.context()))?;
                    writeln!(self.diagnostics, "{}", terminal_text(&prepared.tools))?;
                    writeln!(self.diagnostics, "Prepared ordinary draft:")?;
                    write!(self.diagnostics, "{}", terminal_text(&prepared.input))?;
                    if !prepared.input.ends_with('\n') {
                        writeln!(self.diagnostics)?;
                    }
                    writeln!(
                        self.diagnostics,
                        "Use /retry when idle to send, type a replacement, or /draft clear."
                    )?;
                }
                Err(message) => writeln!(
                    self.diagnostics,
                    "Could not prepare template: {}",
                    terminal_text(&message)
                )?,
            }
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn goal_action(
        &mut self,
        runtime: &mut SessionRuntime,
        command: crate::goal_command::GoalCommand,
    ) -> io::Result<OwnerAction<()>> {
        use crate::goal_command::GoalCommand;
        let mut interrupt = false;
        let message =
            match command {
                GoalCommand::Status => runtime.goal_status_text(),
                GoalCommand::Set {
                    token_budget,
                    objective,
                } => runtime.set_goal(&objective, token_budget).map(|_| {
                    "Session Goal set; automatic work starts when the owner is idle.".to_owned()
                }),
                GoalCommand::Pause => runtime.goal().and_then(|goal| match goal {
                    None => Ok("No Session Goal is set.".to_owned()),
                    Some(goal) if goal.status == codepursuit_storage::GoalStatus::Active => runtime
                        .pause_goal("Paused by user; resume explicitly to continue")
                        .map(|_| {
                            interrupt = turn_in_progress(runtime)
                                || runtime.has_live_background_supervisors();
                            "Session Goal paused.".to_owned()
                        }),
                    Some(goal) if goal.status == codepursuit_storage::GoalStatus::Paused => {
                        runtime.goal_turn_in_progress().and_then(|in_progress| {
                            if !in_progress {
                                return Ok("Session Goal is already paused.".to_owned());
                            }
                            runtime
                                .pause_goal("Paused by user; resume explicitly to continue")
                                .map(|_| {
                                    interrupt = true;
                                    "Session Goal paused.".to_owned()
                                })
                        })
                    }
                    Some(goal)
                        if matches!(
                            goal.status,
                            codepursuit_storage::GoalStatus::Complete
                                | codepursuit_storage::GoalStatus::Blocked
                        ) =>
                    {
                        runtime.goal_turn_in_progress().map(|in_progress| {
                            interrupt = in_progress;
                            if in_progress {
                                format!(
                                    "Session Goal is {}; its final response will be interrupted.",
                                    goal.status.as_str()
                                )
                            } else {
                                format!("Session Goal is already {}.", goal.status.as_str())
                            }
                        })
                    }
                    Some(goal) => Ok(format!("Session Goal is already {}.", goal.status.as_str())),
                }),
                GoalCommand::Resume => runtime.resume_goal().map(|_| {
                    "Session Goal resumed; automatic work starts when the owner is idle.".to_owned()
                }),
                GoalCommand::Clear => runtime.clear_goal().map(|result| {
                    interrupt = result.interrupt;
                    if result.changed {
                        "Session Goal cleared.".to_owned()
                    } else {
                        "No Session Goal is set.".to_owned()
                    }
                }),
                GoalCommand::Budget { token_budget } => runtime.set_goal_budget(token_budget).map(
                    |goal| match token_budget {
                        Some(budget) => format!(
                            "Session Goal token budget set to {budget}; this does not start work."
                        ),
                        None => format!(
                            "Session Goal budget removed; {} known tokens remain recorded.",
                            goal.known_tokens
                        ),
                    },
                ),
            };
        let message = match message {
            Ok(message) => message,
            Err(error) => {
                self.problem(runtime, &crate::owner::session_problem(&error))?;
                return Ok(OwnerAction::Ignore);
            }
        };
        writeln!(self.diagnostics, "{}", terminal_text(&message))?;
        self.diagnostics.flush()?;
        if interrupt {
            self.interrupt(runtime, false)
        } else {
            Ok(OwnerAction::Ignore)
        }
    }

    fn permission_action(
        &mut self,
        runtime: &SessionRuntime,
        command: &str,
    ) -> io::Result<OwnerAction<()>> {
        let value = command.strip_prefix("/permissions").unwrap_or("").trim();
        if value == "rules" {
            return Ok(OwnerAction::ListPermissionRules);
        }
        if value.split_whitespace().next() == Some("revoke") {
            let targets = value.split_whitespace().skip(1).collect::<Vec<_>>();
            match targets.as_slice() {
                ["all"] => return Ok(OwnerAction::RevokePermissionRule { id: None }),
                [target] => {
                    return Ok(OwnerAction::RevokePermissionRule {
                        id: Some((*target).to_owned()),
                    });
                }
                _ => {}
            }
            writeln!(self.diagnostics, "Usage: /permissions revoke <rule-id|all>")?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        if value.is_empty() {
            writeln!(
                self.diagnostics,
                "Permission mode: {} ({})",
                cli_permission_mode_name(runtime.permission_mode()),
                cli_permission_mode_scope(runtime.permission_mode())
            )?;
            writeln!(
                self.diagnostics,
                "Use /permissions rules to list exact-call rules, /permissions revoke <rule-id|all> to remove them, or choose ask|auto|full while idle."
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        let mode = match value {
            "ask" => crate::SessionApproval::Ask,
            "auto" => crate::SessionApproval::Auto,
            "full" => crate::SessionApproval::Full,
            _ => {
                writeln!(
                    self.diagnostics,
                    "Usage: /permissions [ask|auto|full|rules|revoke <rule-id|all>] (ask prompts for non-default requests; auto reviews eligible Host/web requests; full permits authorized intents without prompting and defaults processes to Guarded Host)."
                )?;
                self.diagnostics.flush()?;
                return Ok(OwnerAction::Ignore);
            }
        };
        if turn_in_progress(runtime) {
            writeln!(
                self.diagnostics,
                "Finish or interrupt the active Turn before changing permission mode."
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        Ok(OwnerAction::SetPermissionMode { mode })
    }

    fn plan_action(
        &mut self,
        runtime: &mut SessionRuntime,
        command: &str,
    ) -> io::Result<OwnerAction<()>> {
        use crate::plan_implementation::{self, PlanCommand};
        let value = command.strip_prefix("/plan").unwrap_or("").trim();
        let display = match plan_implementation::parse(value) {
            Ok(Some(PlanCommand::Implement { number })) => {
                return self.plan_implementation_action(runtime, number);
            }
            Ok(Some(PlanCommand::List { before })) => {
                Some(plan_implementation::list(runtime, before))
            }
            Ok(Some(PlanCommand::Show { number })) => {
                Some(plan_implementation::prepare(runtime, Some(number)).map(|draft| draft.input))
            }
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        };
        if let Some(result) = display {
            let text = result.unwrap_or_else(|message| message);
            writeln!(self.diagnostics, "{}", terminal_text(&text))?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        match value {
            "" | "on" => {
                if runtime.collaboration_mode()
                    == codepursuit_storage::SessionCollaborationMode::Plan
                {
                    writeln!(self.diagnostics, "Collaboration mode: plan")?;
                    self.diagnostics.flush()?;
                    return Ok(OwnerAction::Ignore);
                }
                if turn_in_progress(runtime) {
                    writeln!(
                        self.diagnostics,
                        "Finish or interrupt the active Turn before changing collaboration mode."
                    )?;
                    self.diagnostics.flush()?;
                    return Ok(OwnerAction::Ignore);
                }
                Ok(OwnerAction::SetCollaborationMode {
                    mode: codepursuit_storage::SessionCollaborationMode::Plan,
                })
            }
            "off" => {
                if runtime.collaboration_mode()
                    == codepursuit_storage::SessionCollaborationMode::Build
                {
                    writeln!(self.diagnostics, "Collaboration mode: build")?;
                    self.diagnostics.flush()?;
                    return Ok(OwnerAction::Ignore);
                }
                if turn_in_progress(runtime) {
                    writeln!(
                        self.diagnostics,
                        "Finish or interrupt the active Turn before changing collaboration mode."
                    )?;
                    self.diagnostics.flush()?;
                    return Ok(OwnerAction::Ignore);
                }
                Ok(OwnerAction::SetCollaborationMode {
                    mode: codepursuit_storage::SessionCollaborationMode::Build,
                })
            }
            "status" => {
                writeln!(
                    self.diagnostics,
                    "Collaboration mode: {}",
                    cli_collaboration_mode_name(runtime.collaboration_mode())
                )?;
                self.diagnostics.flush()?;
                Ok(OwnerAction::Ignore)
            }
            _ => {
                writeln!(
                    self.diagnostics,
                    "Use /plan on, /plan off or /plan status. Choose an answer with /plan list, /plan show N or /plan implement [N]."
                )?;
                self.diagnostics.flush()?;
                Ok(OwnerAction::Ignore)
            }
        }
    }

    fn plan_implementation_action(
        &mut self,
        runtime: &mut SessionRuntime,
        number: Option<usize>,
    ) -> io::Result<OwnerAction<()>> {
        if self.recovery_edit.is_some()
            || self.unsubmitted.is_some()
            || self.unconfirmed_unsubmitted.is_some()
        {
            writeln!(
                self.diagnostics,
                "Save or cancel the current input edit before preparing an implementation draft."
            )?;
        } else if self.coding_child_prompt.is_some()
            || self.view.runtime.turn.as_ref().is_some_and(|turn| {
                !turn.pending_approvals.is_empty() || turn.pending_interaction.is_some()
            })
        {
            writeln!(
                self.diagnostics,
                "Resolve the pending approval or question before preparing an implementation draft."
            )?;
        } else if self.report_unconfirmed_reservation(runtime)? {
            return Ok(OwnerAction::Ignore);
        } else if runtime.pending_input_material().is_some() {
            writeln!(
                self.diagnostics,
                "Save or discard the pending material before preparing an implementation draft."
            )?;
        } else if !self.composer_autosave_enabled() || !self.recovery_edit_loaded {
            writeln!(
                self.diagnostics,
                "Cannot prepare an implementation draft until the ordinary composer and recovery edit are restored in an interactive CLI."
            )?;
        } else if matches!(
            self.composer_autosave.status(),
            ComposerAutosaveStatus::Failed { .. }
        ) {
            writeln!(
                self.diagnostics,
                "Resolve the ordinary composer save problem with /draft save before preparing an implementation draft."
            )?;
        } else {
            let ordinary = self.composer_autosave_snapshot(self.composer_version);
            if !ordinary.input.is_empty() || !ordinary.attachments.is_empty() {
                writeln!(
                    self.diagnostics,
                    "The ordinary composer already contains a draft or attachments. Send, replace, or clear it before preparing an implementation draft."
                )?;
            } else {
                match crate::plan_implementation::prepare(runtime, number) {
                    Ok(prepared) => {
                        self.shell_composer_input = None;
                        self.rejected_input = Some(prepared.input.clone());
                        self.advance_composer_version();
                        self.observe_composer_change();
                        writeln!(
                            self.diagnostics,
                            "Plan source: {}",
                            terminal_text(&prepared.source)
                        )?;
                        writeln!(self.diagnostics, "Prepared ordinary draft:")?;
                        write!(self.diagnostics, "{}", terminal_text(&prepared.input))?;
                        if !prepared.input.ends_with('\n') {
                            writeln!(self.diagnostics)?;
                        }
                        self.save_composer_version(runtime, self.composer_version)?;
                        if matches!(
                            self.composer_autosave.status(),
                            ComposerAutosaveStatus::Saved { version } if version == self.composer_version
                        ) {
                            writeln!(
                                self.diagnostics,
                                "Implementation draft saved; nothing was sent. In Build, use /retry when idle to send it, type a replacement, or /draft clear."
                            )?;
                            self.diagnostics.flush()?;
                            return Ok(OwnerAction::SetCollaborationMode {
                                mode: codepursuit_storage::SessionCollaborationMode::Build,
                            });
                        }
                    }
                    Err(message) => writeln!(
                        self.diagnostics,
                        "Could not prepare implementation draft: {}",
                        terminal_text(&message)
                    )?,
                }
            }
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn changes_action(
        &mut self,
        runtime: &mut SessionRuntime,
        command: &str,
    ) -> io::Result<OwnerAction<()>> {
        if let Some(request) = file_check_command(command) {
            return self.file_check_action(runtime, request);
        }
        let (scope, path, history, requested_workspace_id) = match parse_changes_command(command) {
            Ok(parsed) => parsed,
            Err(message) => {
                self.problem(
                    runtime,
                    &cli_problem("cli.invalid_changes_command", &message),
                )?;
                return Ok(OwnerAction::Ignore);
            }
        };
        let workspace_id = requested_workspace_id
            .unwrap_or_else(|| runtime.workspace_handle().binding().workspace_id().clone());
        let Some(workspace) = runtime.workspace_handle_by_id(&workspace_id) else {
            let primary = runtime.workspace_handle();
            let linked = runtime.linked_workspace_handle();
            let mut configured = vec![primary.binding().workspace_id().as_str().to_owned()];
            if let Some(linked) = linked {
                configured.push(linked.binding().workspace_id().as_str().to_owned());
            }
            self.problem(
                runtime,
                &cli_problem(
                    "cli.invalid_changes_workspace",
                    &format!(
                        "Workspace ID {} is not configured for this Session; configured IDs: {}",
                        workspace_id.as_str(),
                        configured.join(", ")
                    ),
                ),
            )?;
            return Ok(OwnerAction::Ignore);
        };
        self.cancel_changes_worker();
        if history {
            let path = path
                .as_deref()
                .expect("the /changes parser requires a path for managed history");
            let history = match managed_mutation_history(
                runtime.projection(),
                &workspace_id,
                path,
                |reference| {
                    runtime
                        .read_managed_blob(reference)
                        .map_err(|error| error.to_string())
                },
            ) {
                Ok(history) => history,
                Err(error) => {
                    self.problem(
                        runtime,
                        &cli_problem("cli.changes_failed", &error.to_string()),
                    )?;
                    return Ok(OwnerAction::Ignore);
                }
            };
            runtime.update_product_view(&mut self.view);
            let verifications = recorded_verifications(&self.view);
            write_managed_history(
                &mut *self.diagnostics,
                self.view.session_id.as_str(),
                &workspace_id,
                path,
                &history,
                &verifications,
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        let generation = self.changes_generation;
        let session_id = runtime.projection().session_id().clone();
        let cancellation = ProcessCancellation::default();
        let worker_cancellation = cancellation.clone();
        let sender = self.changes_sender.clone();
        let _ = thread::spawn(move || {
            let result = load_changes(
                workspace.as_ref(),
                &scope,
                path.as_deref(),
                &worker_cancellation,
            );
            let changes = ChangesResult {
                generation,
                session_id,
                path,
                result,
            };
            let _ = sender.send(OwnerEvent::Input(CliInput::Changes(Box::new(changes))));
        });
        self.changes_worker = Some(cancellation);
        writeln!(self.diagnostics, "Reading workspace changes…")?;
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn file_check_action(
        &mut self,
        runtime: &mut SessionRuntime,
        request: Result<FileCheckRequest, String>,
    ) -> io::Result<OwnerAction<()>> {
        let request = match request {
            Ok(request) => request,
            Err(message) => {
                self.problem(
                    runtime,
                    &cli_problem("cli.invalid_changes_command", &message),
                )?;
                return Ok(OwnerAction::Ignore);
            }
        };
        runtime.update_product_view(&mut self.view);
        let checks = recorded_verifications(&self.view);
        match request {
            FileCheckRequest::List => {
                self.cancel_changes_worker();
                for line in file_checks::history(&checks, false) {
                    writeln!(self.diagnostics, "{line}")?;
                }
            }
            FileCheckRequest::Result => {
                writeln!(
                    self.diagnostics,
                    "CLI file comparisons are printed when ready."
                )?;
            }
            selection @ (FileCheckRequest::Latest | FileCheckRequest::Exact(_, _)) => {
                let identity = match &selection {
                    FileCheckRequest::Exact(attempt, effect) => Some((attempt, effect)),
                    _ => None,
                };
                let check = match file_checks::select(&checks, identity) {
                    Ok(check) => check.clone(),
                    Err(message) => {
                        self.problem(runtime, &cli_problem("cli.file_check_selection", &message))?;
                        return Ok(OwnerAction::Ignore);
                    }
                };
                self.cancel_changes_worker();
                let generation = self.changes_generation;
                let session_id = self.view.session_id.clone();
                let database_path = runtime.database_path().to_path_buf();
                let mut roots = vec![runtime.workspace_handle()];
                roots.extend(runtime.linked_workspace_handle());
                self.queue_file_check(FileCheckJob {
                    generation,
                    session_id,
                    check,
                    database_path,
                    roots,
                });
                writeln!(self.diagnostics, "Reading verification file versions…")?;
            }
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn review_action(
        &mut self,
        runtime: &mut SessionRuntime,
        command: &str,
    ) -> io::Result<OwnerAction<()>> {
        let selection = match crate::review::parse_review_selection(command) {
            Ok(parsed) => parsed,
            Err(message) => {
                self.problem(
                    runtime,
                    &cli_problem("cli.invalid_review_command", &message),
                )?;
                return Ok(OwnerAction::Ignore);
            }
        };
        if turn_in_progress(runtime) {
            self.problem(runtime, &crate::owner::command_in_progress_problem())?;
            return Ok(OwnerAction::Ignore);
        }
        Ok(OwnerAction::DirectReview {
            request: DirectReviewRequest {
                command_id: command_id(runtime, "review"),
                turn_id: TurnId::new(format!(
                    "{}:cli:review:{}",
                    runtime.projection().session_id().as_str(),
                    runtime.projection().revision().0
                ))
                .expect("Session and revision form a non-empty review Turn ID"),
                selection,
            },
            metadata: (),
        })
    }

    fn skills_action(&mut self, runtime: &mut SessionRuntime) -> io::Result<OwnerAction<()>> {
        let instruction_status = runtime.instruction_status();
        let catalog = match runtime.discover_skills() {
            Ok(catalog) => catalog,
            Err(error) => {
                self.problem(
                    runtime,
                    &cli_problem("cli.skills_failed", &error.to_string()),
                )?;
                return Ok(OwnerAction::Ignore);
            }
        };
        crate::skills::write_catalog(&mut *self.diagnostics, &catalog, instruction_status.policy)?;
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn changes_result(
        &mut self,
        runtime: &mut SessionRuntime,
        result: ChangesResult,
    ) -> io::Result<OwnerAction<()>> {
        if result.generation != self.changes_generation
            || &result.session_id != runtime.projection().session_id()
        {
            return Ok(OwnerAction::Ignore);
        }
        self.changes_worker = None;
        if self.last_prompt.take().is_some() {
            writeln!(self.diagnostics)?;
        }
        let path = result.path;
        let (listing, patch) = match result.result {
            Ok(result) => result,
            Err(error) => {
                self.problem(
                    runtime,
                    &cli_problem("cli.changes_failed", &error.to_string()),
                )?;
                return Ok(OwnerAction::Ignore);
            }
        };
        runtime.update_product_view(&mut self.view);
        let verifications = recorded_verifications(&self.view);
        write_changes(
            &mut *self.diagnostics,
            self.view.session_id.as_str(),
            &listing,
            &verifications,
            path.as_deref(),
            patch.as_ref(),
        )?;
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn cancel_changes_worker(&mut self) {
        self.changes_generation = self.changes_generation.wrapping_add(1);
        if let Some(worker) = self.changes_worker.take() {
            worker.cancel();
        }
        self.file_check_pending = None;
        if let Some(worker) = &self.file_check_worker {
            worker.cancel();
        }
    }

    fn queue_file_check(&mut self, job: FileCheckJob) {
        if let Some(worker) = &self.file_check_worker {
            worker.cancel();
            self.file_check_pending = Some(job);
        } else {
            self.file_check_worker = Some(spawn_file_check(
                job,
                self.changes_sender.clone(),
                |result| CliInput::FileCheck(Box::new(result)),
            ));
        }
    }

    fn answerable_question(&self) -> Option<&UserInteractionSnapshot> {
        if self.coding_child_prompt.is_some() || self.unsubmitted.is_some() {
            return None;
        }
        self.view
            .runtime
            .turn
            .as_ref()
            .filter(|turn| turn.pending_approvals.is_empty())
            .and_then(|turn| turn.pending_interaction.as_ref())
    }

    fn question_answer(
        &mut self,
        runtime: &SessionRuntime,
        interaction: &UserInteractionSnapshot,
        answer: String,
    ) -> io::Result<OwnerAction<()>> {
        if !self.attachments.is_empty() {
            writeln!(
                self.diagnostics,
                "Draft attachments stay queued for your next question."
            )?;
            self.diagnostics.flush()?;
        }
        Ok(command_action(
            runtime,
            RuntimeCommand::UserResponse {
                command_id: command_id(runtime, "answer"),
                expected_revision: runtime.projection().revision(),
                tool_call_id: interaction.tool_call_id.clone(),
                intent_digest: IntentDigest::new(interaction.intent_digest.clone())
                    .expect("snapshot interaction digest is non-empty"),
                answer,
            },
        ))
    }

    fn answer_command_action(
        &mut self,
        runtime: &SessionRuntime,
        question: Option<&UserInteractionSnapshot>,
        command: Result<&str, &'static str>,
    ) -> io::Result<OwnerAction<()>> {
        match (question, command) {
            (Some(question), Ok(answer)) => {
                self.question_answer(runtime, question, answer.to_owned())
            }
            (Some(_), Err(message)) => {
                writeln!(self.diagnostics, "{message}")?;
                self.diagnostics.flush()?;
                Ok(OwnerAction::Ignore)
            }
            (None, _) => {
                writeln!(
                    self.diagnostics,
                    "/answer is only available while a question is pending."
                )?;
                self.diagnostics.flush()?;
                Ok(OwnerAction::Ignore)
            }
        }
    }

    fn semantic_input(
        &mut self,
        runtime: &mut SessionRuntime,
        input: String,
        input_echoes_to_diagnostics: bool,
    ) -> io::Result<OwnerAction<()>> {
        if !(input.starts_with('!') && self.answerable_question().is_some())
            && let Some(action) = self.local_shell_submission(&input)?
        {
            return Ok(action);
        }
        let turn = self.view.runtime.turn.clone();
        if let Some(turn) = turn.as_ref() {
            if !turn.pending_approvals.is_empty() {
                if !self.interactive_approval {
                    let problem = approval_required_problem(runtime.permission_mode());
                    self.problem(runtime, &problem)?;
                    self.exit = Some(RunExit::ActionRequired);
                    return Ok(OwnerAction::Exit);
                }
                return self.keep_approval_input(runtime, input);
            }
            if let Some(interaction) = turn.pending_interaction.as_ref() {
                if self.answerable_question().is_some()
                    && let Some(command) = answer_command(&input)
                {
                    return self.answer_command_action(runtime, Some(interaction), command);
                }
                return self.question_answer(runtime, interaction, input);
            }
            if turn.state == SnapshotTurnState::RecoveryRequired {
                self.problem(runtime, &crate::owner::command_in_progress_problem())?;
                return Ok(OwnerAction::Ignore);
            }
        }
        if self.coding_child_prompt.is_none()
            && self.unsubmitted.is_none()
            && !self.recovery_edit_active()
            && let Some(command) = answer_command(&input)
        {
            return self.answer_command_action(runtime, None, command);
        }
        if input.trim().is_empty() {
            return Ok(OwnerAction::Ignore);
        }
        if runtime.unconfirmed_input_reservation().is_some() {
            let changed = self.shell_composer_input.take().is_some()
                || self.rejected_input.as_deref() != Some(input.as_str());
            if changed {
                self.rejected_input = Some(input);
                self.advance_composer_version();
                self.observe_composer_change();
            }
            self.report_unconfirmed_reservation(runtime)?;
            return Ok(OwnerAction::Ignore);
        }
        if turn_in_progress(runtime) {
            if self.one_turn {
                if self.interactive && self.interactive_approval {
                    return self.keep_approval_input(runtime, input);
                }
                self.problem(runtime, &crate::owner::command_in_progress_problem())?;
            } else {
                let changed = self.shell_composer_input.take().is_some()
                    || self.rejected_input.as_deref() != Some(input.as_str());
                if changed {
                    self.rejected_input = Some(input);
                    self.advance_composer_version();
                }
                let source = Some(InputConsumption::Composer {
                    version: self.composer_version,
                });
                match runtime.enqueue_interactive_follow_up(
                    self.rejected_input.clone().unwrap_or_default(),
                    self.attachments.clone(),
                    false,
                    source,
                ) {
                    Ok(crate::session::EnqueueInputOutcome::NotReserved(_)) => {
                        self.last_input_failed = true;
                        if changed {
                            self.observe_composer_change();
                        }
                        writeln!(
                            self.diagnostics,
                            "Recovery capacity is full; the input and attachments remain in the composer. Use /draft list to free a recovery slot."
                        )?;
                    }
                    Ok(outcome) => match outcome {
                        crate::session::EnqueueInputOutcome::Queued(_, receipt) => {
                            self.apply_reservation_receipt(&receipt);
                            self.last_input_failed = false;
                            self.sync_durable_queue(runtime)?;
                            writeln!(
                                self.diagnostics,
                                "Queued follow-up {} for the next Turn. /queue to inspect.",
                                self.follow_ups.len()
                            )?;
                        }
                        crate::session::EnqueueInputOutcome::Recovered(item, receipt) => {
                            self.apply_reservation_receipt(&receipt);
                            self.last_input_failed = true;
                            let status = if item.state == RecoveredInputState::Unknown {
                                "Follow-up outcome is unknown"
                            } else {
                                "Follow-up could not be queued"
                            };
                            writeln!(
                                self.diagnostics,
                                "{status}; see /draft list for recovered {}. {}",
                                terminal_text(&item.recovery_id),
                                terminal_text(item.reason.as_deref().unwrap_or(""))
                            )?;
                        }
                        crate::session::EnqueueInputOutcome::NotReserved(_) => unreachable!(
                            "unreserved input was handled before releasing the composer"
                        ),
                    },
                    Err(error) => {
                        self.last_input_failed = true;
                        if changed {
                            self.observe_composer_change();
                        }
                        writeln!(
                            self.diagnostics,
                            "Could not queue retained input: {}",
                            terminal_text(&error.to_string())
                        )?;
                        self.report_unconfirmed_reservation(runtime)?;
                    }
                }
                self.diagnostics.flush()?;
            }
            return Ok(OwnerAction::Ignore);
        }
        let changed = self.shell_composer_input.take().is_some()
            || self.rejected_input.as_deref() != Some(input.as_str());
        if changed {
            self.rejected_input = Some(input);
            self.advance_composer_version();
        }
        let action = self.submit_composer(runtime, input_echoes_to_diagnostics)?;
        if changed && matches!(action, OwnerAction::Ignore) {
            self.observe_composer_change();
        }
        Ok(action)
    }

    fn local_shell_submission(&mut self, input: &str) -> io::Result<Option<OwnerAction<()>>> {
        let parsed = parse_local_shell_submission(input);
        if !matches!(parsed, Ok(None)) && self.shell_composer_input.is_none() {
            self.shell_composer_input = Some(self.rejected_input.clone());
        }
        match parsed {
            Ok(None) => {
                self.pending_local_shell = None;
                Ok(None)
            }
            Err(message) => {
                self.pending_local_shell = None;
                self.rejected_input = Some(input.to_owned());
                self.advance_composer_version();
                writeln!(self.diagnostics, "{}", terminal_text(message))?;
                self.diagnostics.flush()?;
                Ok(Some(OwnerAction::Ignore))
            }
            Ok(Some(_command)) if !self.attachments.is_empty() => {
                self.pending_local_shell = None;
                self.rejected_input = Some(input.to_owned());
                self.advance_composer_version();
                writeln!(
                    self.diagnostics,
                    "Local shell commands cannot use pending attachments. Detach them or keep them for a normal task."
                )?;
                self.diagnostics.flush()?;
                Ok(Some(OwnerAction::Ignore))
            }
            Ok(Some(command)) => {
                self.rejected_input = Some(input.to_owned());
                self.advance_composer_version();
                self.pending_local_shell = Some((
                    self.composer_version,
                    command.to_owned(),
                    self.view.ledger_entries,
                ));
                Ok(Some(OwnerAction::LocalShell {
                    command: command.to_owned(),
                    source: None,
                }))
            }
        }
    }

    fn submit_composer(
        &mut self,
        runtime: &mut SessionRuntime,
        input_echoes_to_diagnostics: bool,
    ) -> io::Result<OwnerAction<()>> {
        if self.report_unconfirmed_reservation(runtime)? {
            return Ok(OwnerAction::Ignore);
        }
        let command_id = runtime.new_interactive_command_id();
        let turn_id = TurnId::new(format!("{}:turn", command_id.as_str()))
            .expect("generated command ID forms a Turn ID");
        let command = RuntimeCommand::StartTurn {
            command_id: command_id.clone(),
            expected_revision: runtime.projection().revision(),
            turn_id: turn_id.clone(),
            input: self.rejected_input.clone().unwrap_or_default(),
            attachments: self.attachments.clone(),
        };
        let source = if self.one_turn {
            None
        } else {
            Some(InputConsumption::Composer {
                version: self.composer_version,
            })
        };
        let receipt = match runtime.reserve_interactive_input(&command, source) {
            Ok(crate::session::InputAdmissionOutcome::Reserved(receipt)) => receipt,
            Ok(crate::session::InputAdmissionOutcome::NotReserved(_)) => {
                self.last_input_failed = true;
                if self.is_json_run() {
                    self.run_input_failure = Some(RunInputFailure::rejected(
                        Some(self.view.session_id.clone()),
                        InterfaceProblem {
                            code: "session.input_recovery_limit".into(),
                            message: "Recovery capacity is full. This input was not saved or sent.".into(),
                            cause_class: InterfaceCauseClass::Recovery,
                            remediation: "Use /draft list in an interactive session to review recovered inputs and free a slot.".into(),
                        },
                    ));
                    self.exit = Some(RunExit::Failed);
                    return Ok(OwnerAction::Exit);
                }
                writeln!(
                    self.diagnostics,
                    "Recovery capacity is full; the input and attachments remain in the composer. Use /draft list to free a recovery slot."
                )?;
                self.diagnostics.flush()?;
                return Ok(if self.one_turn {
                    self.exit = Some(RunExit::Failed);
                    OwnerAction::Exit
                } else {
                    OwnerAction::Ignore
                });
            }
            Err(error) => {
                self.last_input_failed = true;
                if self.is_json_run() {
                    self.run_input_failure = Some(match runtime.unconfirmed_input_reservation() {
                        Some(pending) => {
                            RunInputFailure::unconfirmed(&self.view.session_id, &pending.reason)
                        }
                        None => RunInputFailure::rejected(
                            Some(self.view.session_id.clone()),
                            crate::owner::session_problem(&error),
                        ),
                    });
                    self.exit = Some(RunExit::Failed);
                    return Ok(OwnerAction::Exit);
                }
                writeln!(
                    self.diagnostics,
                    "Could not submit retained input: {}",
                    terminal_text(&error.to_string())
                )?;
                self.report_unconfirmed_reservation(runtime)?;
                self.diagnostics.flush()?;
                return Ok(if self.one_turn {
                    self.exit = Some(RunExit::Failed);
                    OwnerAction::Exit
                } else {
                    OwnerAction::Ignore
                });
            }
        };
        Ok(self.confirmed_interactive_command(
            runtime,
            command,
            receipt,
            input_echoes_to_diagnostics,
        ))
    }

    fn start_queued_submission(
        &mut self,
        runtime: &SessionRuntime,
        submission: QueuedInput,
    ) -> OwnerAction<()> {
        // A single user submission can span several model/tool attempts. Keep
        // one human progress marker for that submission instead of restarting
        // the short phase stream for every attempt.
        self.last_activity = None;
        if submission.blocked {
            self.queue_paused = true;
            return OwnerAction::Ignore;
        }
        self.pending_queued_start = Some(submission.queue_id.clone());
        let turn_id = start_turn_id(runtime);
        let revision = runtime.projection().revision();
        let command = RuntimeCommand::StartTurn {
            command_id: command_id(runtime, "turn"),
            expected_revision: revision,
            turn_id,
            input: submission.input,
            attachments: submission.attachments,
        };
        OwnerAction::QueuedStart {
            command,
            queue_id: submission.queue_id,
            cursor: runtime.cursor(),
            metadata: (),
        }
    }

    fn render_queue(&mut self) -> io::Result<()> {
        writeln!(
            self.diagnostics,
            "Follow-ups: {}{}",
            self.follow_ups.len(),
            if self.queue_paused { " (paused)" } else { "" }
        )?;
        for (index, submission) in self.follow_ups.iter().enumerate() {
            writeln!(
                self.diagnostics,
                "  {}. {} [{}]{} {}",
                index + 1,
                terminal_text(&submission.queue_id),
                if submission.guidance {
                    "guidance"
                } else {
                    "follow-up"
                },
                if submission.blocked {
                    " [unconfirmed]"
                } else {
                    " [saved]"
                },
                terminal_text(&submission.input)
            )?;
            for path in &submission.attachments {
                writeln!(
                    self.diagnostics,
                    "     attachment: {}",
                    terminal_text(&path.display_label())
                )?;
            }
        }
        self.diagnostics.flush()
    }

    fn show_queued_follow_up(
        &mut self,
        runtime: &SessionRuntime,
        queue_id: &str,
    ) -> io::Result<OwnerAction<()>> {
        self.sync_durable_queue(runtime)?;
        if let Some(item) = self
            .follow_ups
            .iter()
            .find(|item| item.queue_id == queue_id)
        {
            writeln!(
                self.diagnostics,
                "Queued {} [{}]{}:",
                terminal_text(&item.queue_id),
                if item.guidance {
                    "guidance"
                } else {
                    "follow-up"
                },
                if item.blocked {
                    " [unconfirmed]"
                } else {
                    " [saved]"
                }
            )?;
            writeln!(self.diagnostics, "{}", terminal_text(&item.input))?;
            for attachment in &item.attachments {
                writeln!(
                    self.diagnostics,
                    "  attachment: {}",
                    terminal_text(&attachment.display_label())
                )?;
                if let Some((result, origin)) = attachment.fixed_image_source() {
                    writeln!(
                        self.diagnostics,
                        "    image: {} bytes · {}",
                        result.size_bytes(),
                        terminal_text(&image::transform_label(origin))
                    )?;
                }
            }
        } else {
            writeln!(
                self.diagnostics,
                "No queued item with ID {}.",
                terminal_text(queue_id)
            )?;
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn recall_queued_follow_up(
        &mut self,
        runtime: &mut SessionRuntime,
    ) -> io::Result<OwnerAction<()>> {
        self.queue_item_action(runtime, None, QueueItemOperation::Recall)
    }

    fn queue_item_action(
        &mut self,
        runtime: &mut SessionRuntime,
        queue_id: Option<&str>,
        operation: QueueItemOperation,
    ) -> io::Result<OwnerAction<()>> {
        let verb = match operation {
            QueueItemOperation::Recall => "recall",
            QueueItemOperation::Delete => "delete",
            QueueItemOperation::First => "prioritize",
        };
        if self.report_unconfirmed_reservation(runtime)? {
            return Ok(OwnerAction::Ignore);
        }
        let busy = turn_in_progress(runtime);
        if (busy && operation == QueueItemOperation::Recall)
            || self.view.runtime.turn.as_ref().is_some_and(|turn| {
                turn.state == SnapshotTurnState::RecoveryRequired
                    || !turn.pending_approvals.is_empty()
                    || turn.pending_interaction.is_some()
            })
            || self.pending_submission.is_some()
            || self.pending_queued_start.is_some()
        {
            writeln!(
                self.diagnostics,
                "Finish or interrupt the current Turn before trying to {verb} a queued follow-up."
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        if let Some(id) = queue_id
            && !self.follow_ups.iter().any(|item| item.queue_id == id)
        {
            self.sync_durable_queue(runtime)?;
        }
        let submission = match queue_id {
            Some(id) => self.follow_ups.iter().find(|item| item.queue_id == id),
            None => self.follow_ups.front(),
        }
        .cloned();
        let Some(submission) = submission else {
            if let Some(id) = queue_id {
                writeln!(
                    self.diagnostics,
                    "No queued item with ID {}.",
                    terminal_text(id)
                )?;
            } else {
                writeln!(self.diagnostics, "No queued follow-up to recall.")?;
            }
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        };
        if !busy && !self.queue_paused {
            writeln!(
                self.diagnostics,
                "Pause the follow-up queue before trying to {verb} an item."
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        if operation == QueueItemOperation::First {
            match crate::owner::prioritize_follow_up(
                runtime,
                &mut self.follow_ups,
                &submission.queue_id,
            ) {
                Ok(()) => writeln!(
                    self.diagnostics,
                    "First in queue: {}. This item has not been sent.",
                    terminal_text(&submission.queue_id)
                )?,
                Err(message) => {
                    self.queue_paused = true;
                    writeln!(self.diagnostics, "{}", terminal_text(&message))?;
                }
            }
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        if submission.blocked {
            writeln!(
                self.diagnostics,
                "The queue operation is still unconfirmed; reopen the Session before changing or sending this item."
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        if operation == QueueItemOperation::Recall
            && (self.rejected_input.is_some()
                || !self.attachments.is_empty()
                || self.shell_composer_input.is_some()
                || self.recovery_edit.is_some()
                || self.unsubmitted.is_some()
                || self.unconfirmed_unsubmitted.is_some()
                || runtime.pending_input_material().is_some())
        {
            writeln!(
                self.diagnostics,
                "Cannot recall over an unsent input, draft attachments, or input edit. Finish or clear it first."
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        if operation == QueueItemOperation::Recall
            && self.interactive
            && (!self.input_draft_loaded || !self.recovery_edit_loaded)
        {
            writeln!(
                self.diagnostics,
                "Cannot recall until the ordinary draft and recovery edit have been restored."
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        if operation == QueueItemOperation::Recall
            && matches!(
                self.composer_autosave.status(),
                ComposerAutosaveStatus::Failed { .. }
            )
        {
            writeln!(
                self.diagnostics,
                "Resolve the ordinary composer save problem with /draft save before recalling."
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        let queue_id = submission.queue_id.as_str();
        match runtime.recall_follow_up(queue_id) {
            Ok(Some(recalled)) => {
                if let Some(index) = self
                    .follow_ups
                    .iter()
                    .position(|item| item.queue_id == queue_id)
                {
                    self.follow_ups.remove(index);
                }
                self.queue_paused &= !self.follow_ups.is_empty();
                if operation == QueueItemOperation::Recall {
                    self.rejected_input = Some(recalled.input);
                    self.attachments = recalled.attachments;
                    self.advance_composer_version();
                    self.shell_composer_input = None;
                    self.observe_composer_change();
                    writeln!(
                        self.diagnostics,
                        "Restored the queued input as an editable path draft. /retry reads current file and Skill contents; refresh changed line ranges with /attach-lines first."
                    )?;
                } else {
                    writeln!(
                        self.diagnostics,
                        "Deleted queued item {}.",
                        terminal_text(queue_id)
                    )?;
                }
            }
            Ok(None) => {
                self.follow_ups.retain(|item| item.queue_id != queue_id);
                self.sync_durable_queue(runtime)?;
                self.queue_paused = !self.follow_ups.is_empty();
                writeln!(
                    self.diagnostics,
                    "Queued item {} is no longer durable; it may already have been consumed.",
                    terminal_text(queue_id)
                )?;
            }
            Err(error) => {
                if error.is_follow_up_queue_outcome_unknown()
                    && let Some(item) = self
                        .follow_ups
                        .iter_mut()
                        .find(|item| item.queue_id == queue_id)
                {
                    item.blocked = true;
                }
                self.queue_paused = true;
                writeln!(
                    self.diagnostics,
                    "Could not {verb} queued item {} ({}); the queue remains paused{}.",
                    terminal_text(queue_id),
                    terminal_text(&error.to_string()),
                    if error.is_follow_up_queue_outcome_unknown() {
                        " and this item is unconfirmed"
                    } else {
                        ""
                    }
                )?;
            }
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn tools_action(
        &mut self,
        runtime: &SessionRuntime,
        command: &str,
    ) -> io::Result<OwnerAction<()>> {
        runtime.update_product_view(&mut self.view);
        let Some(turn) = self.view.runtime.turn.as_ref() else {
            writeln!(self.diagnostics, "Current Turn Tools: none")?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        };
        let turn_id = &turn.turn_id;
        let tools = self
            .view
            .items
            .iter()
            .filter(|item| match &item.content {
                ProductViewContent::Tool(tool) => tool.turn_id == *turn_id,
                ProductViewContent::ToolRejected { turn_id: id, .. } => id == turn_id,
                _ => false,
            })
            .collect::<Vec<_>>();
        let argument = command
            .strip_prefix("/tools")
            .expect("tools_action receives a tools command")
            .trim();
        if argument.is_empty() {
            writeln!(self.diagnostics, "Current Turn Tools:")?;
            writeln!(
                self.diagnostics,
                "  session: {}",
                terminal_text(self.view.session_id.as_str())
            )?;
            writeln!(
                self.diagnostics,
                "  turn: {}",
                terminal_text(turn_id.as_str())
            )?;
            if tools.is_empty() {
                writeln!(self.diagnostics, "  none")?;
            } else {
                let active_turn_id = active_turn_for_view(&self.view);
                for (index, item) in tools.iter().enumerate() {
                    let tool = match &item.content {
                        ProductViewContent::Tool(tool) => tool,
                        ProductViewContent::ToolRejected { operation, .. } => {
                            writeln!(
                                self.diagnostics,
                                "  {}. [not executed] {}",
                                index + 1,
                                terminal_text(operation)
                            )?;
                            continue;
                        }
                        _ => unreachable!("filtered to current Turn Tool entries"),
                    };
                    let state = human_tool_status(tool, active_turn_id);
                    let operation = crate::tool_output::operation_label(tool);
                    let subject = crate::tool_output::tool_subject(tool);
                    if subject.is_empty() {
                        writeln!(
                            self.diagnostics,
                            "  {}. [{}] {}",
                            index + 1,
                            state,
                            terminal_text(operation)
                        )?;
                    } else {
                        writeln!(
                            self.diagnostics,
                            "  {}. [{}] {} · {}",
                            index + 1,
                            state,
                            terminal_text(operation),
                            terminal_text(&subject)
                        )?;
                    }
                }
            }
            writeln!(self.diagnostics, "Use /tools N to inspect a Tool result.")?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }

        let Some((index, output)) = tool_detail_request(argument) else {
            writeln!(
                self.diagnostics,
                "Usage: /tools [N [stdout|stderr [OFFSET]]]"
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        };
        let Some(item) = tools.get(index - 1) else {
            writeln!(
                self.diagnostics,
                "Tool number {index} is not in the current Turn ({} Tool(s)).",
                tools.len()
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        };
        if let Some((stream, offset)) = output {
            let ProductViewContent::Tool(tool) = &item.content else {
                writeln!(
                    self.diagnostics,
                    "Tool {index} did not run. Use /tools {index} to read the reason."
                )?;
                self.diagnostics.flush()?;
                return Ok(OwnerAction::Ignore);
            };
            render_retained_tool_output(
                runtime,
                &mut *self.diagnostics,
                tool,
                index,
                stream,
                offset,
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        writeln!(self.diagnostics, "Tool {index} details:")?;
        writeln!(
            self.diagnostics,
            "  session: {}",
            terminal_text(self.view.session_id.as_str())
        )?;
        writeln!(
            self.diagnostics,
            "  turn: {}",
            terminal_text(turn_id.as_str())
        )?;
        let active_turn_id = active_turn_for_view(&self.view);
        let mut sink = io::sink();
        render_item(
            &mut sink,
            &mut *self.diagnostics,
            item,
            active_turn_id,
            self.view.plan.as_ref(),
            None,
            true,
        )?;
        if let ProductViewContent::Tool(tool) = &item.content
            && let Some(CanonicalToolOutcome::Effect(effect)) = &tool.outcome
            && let Some(result) = &effect.result
            && result.sensitivity() != ToolResultSensitivity::Sensitive
        {
            for reference in result.output_references() {
                writeln!(
                    self.diagnostics,
                    "Read retained {}: /tools {index} {} [OFFSET]",
                    reference.stream.as_str(),
                    reference.stream.as_str(),
                )?;
            }
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn receive_material(
        &mut self,
        runtime: &mut SessionRuntime,
        text: &str,
    ) -> io::Result<OwnerAction<()>> {
        if runtime.pending_input_material().is_some() {
            writeln!(
                self.diagnostics,
                "An earlier material is still unsaved; save or discard it before adding another. This input was not saved."
            )?;
            write_recoverable_material(&mut *self.diagnostics, text)?;
        } else {
            match runtime.create_input_material(text) {
                Ok(outcome) => self.report_material_save(outcome)?,
                Err(error) => {
                    writeln!(
                        self.diagnostics,
                        "Could not save material: {}",
                        terminal_text(&error.to_string())
                    )?;
                    write_recoverable_material(&mut *self.diagnostics, text)?;
                }
            }
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn report_material_save(
        &mut self,
        outcome: crate::session::MaterialSaveOutcome,
    ) -> io::Result<()> {
        match outcome {
            crate::session::MaterialSaveOutcome::Saved(material) => {
                writeln!(
                    self.diagnostics,
                    "Saved material {} ({} bytes). Nothing was selected or sent; use /material show ID and /material select ID RANGE.",
                    terminal_text(&material.material_id),
                    material.source_blob.size_bytes()
                )?;
            }
            crate::session::MaterialSaveOutcome::Pending {
                material_id,
                outcome_unknown,
                reason,
            } => {
                let status = if outcome_unknown {
                    "save outcome is unconfirmed"
                } else {
                    "save failed"
                };
                writeln!(
                    self.diagnostics,
                    "Material {} {status}: {}. The complete candidate remains available; use /material show ID, /exit to retry saving, or /material delete ID to discard it.",
                    terminal_text(&material_id),
                    terminal_text(&reason)
                )?;
            }
        }
        Ok(())
    }

    fn parsed_material_action(
        &mut self,
        runtime: &mut SessionRuntime,
        command: Result<MaterialCommand, String>,
    ) -> io::Result<OwnerAction<()>> {
        match command {
            Ok(command) => self.material_action(runtime, command),
            Err(message) => {
                writeln!(self.diagnostics, "{}", terminal_text(&message))?;
                self.diagnostics.flush()?;
                Ok(OwnerAction::Ignore)
            }
        }
    }

    fn material_action(
        &mut self,
        runtime: &mut SessionRuntime,
        command: MaterialCommand,
    ) -> io::Result<OwnerAction<()>> {
        match command {
            MaterialCommand::List => {
                let materials = match runtime.input_materials() {
                    Ok(materials) => {
                        if materials.is_empty() {
                            writeln!(self.diagnostics, "Materials: none")?;
                        } else {
                            writeln!(self.diagnostics, "Materials:")?;
                            for material in &materials {
                                writeln!(
                                    self.diagnostics,
                                    "  {} · {} bytes",
                                    terminal_text(&material.material_id),
                                    material.source_blob.size_bytes()
                                )?;
                            }
                        }
                        materials
                    }
                    Err(error) => {
                        self.problem(
                            runtime,
                            &cli_problem("cli.material_list_failed", &error.to_string()),
                        )?;
                        Vec::new()
                    }
                };
                if let Some(pending) = runtime.pending_input_material() {
                    let status = if pending.outcome_unknown {
                        "save unconfirmed"
                    } else {
                        "save failed"
                    };
                    writeln!(
                        self.diagnostics,
                        "  {} · {} bytes · {status}: {}",
                        terminal_text(&pending.material_id),
                        pending.text.len(),
                        terminal_text(&pending.reason)
                    )?;
                }
                self.write_material_selection(&materials)?;
            }
            MaterialCommand::Add(raw_path) => {
                if runtime.pending_input_material().is_some() {
                    writeln!(
                        self.diagnostics,
                        "An earlier material is still unsaved; use /exit to retry saving or /material delete ID to discard it before importing another."
                    )?;
                } else {
                    match runtime.import_input_material(&raw_path) {
                        Ok(outcome) => self.report_material_save(outcome)?,
                        Err(error) => self.problem(
                            runtime,
                            &cli_problem("cli.material_import_failed", &error.to_string()),
                        )?,
                    }
                }
            }
            MaterialCommand::Show(id) => {
                let material_id = match resolve_cli_material_id(runtime, &id) {
                    Ok(material_id) => material_id,
                    Err(error) => {
                        self.problem(runtime, &cli_problem("cli.material_show_failed", &error))?;
                        return Ok(OwnerAction::Ignore);
                    }
                };
                if let Some(pending) = runtime
                    .pending_input_material()
                    .filter(|pending| pending.material_id == material_id)
                {
                    writeln!(self.diagnostics, "Pending material {}:", terminal_text(&id))?;
                    write_recoverable_material(&mut *self.diagnostics, &pending.text)?;
                } else {
                    match runtime.input_material_text(&material_id) {
                        Ok(text) => {
                            writeln!(
                                self.diagnostics,
                                "Material {} · {} bytes:",
                                terminal_text(&id),
                                text.len()
                            )?;
                            write!(self.diagnostics, "{}", terminal_text(&text))?;
                            if !text.ends_with('\n') {
                                writeln!(self.diagnostics)?;
                            }
                        }
                        Err(error) => self.problem(
                            runtime,
                            &cli_problem("cli.material_show_failed", &error.to_string()),
                        )?,
                    }
                }
            }
            command @ (MaterialCommand::Select { .. }
            | MaterialCommand::Replace { .. }
            | MaterialCommand::Unselect { .. }) => {
                if self.unsubmitted.is_some()
                    && self.unconfirmed_unsubmitted.is_some()
                    && self.report_unconfirmed_reservation(runtime)?
                {
                    return Ok(OwnerAction::Ignore);
                }
                let before = self.active_attachments().to_vec();
                let result = match command {
                    MaterialCommand::Select { id, range } => {
                        runtime.select_input_material(&id, range, self.active_attachments_mut())
                    }
                    MaterialCommand::Replace { id, index, range } => runtime
                        .change_input_material_selection(
                            &id,
                            index,
                            Some(range),
                            self.active_attachments_mut(),
                        ),
                    MaterialCommand::Unselect { id, index } => runtime
                        .change_input_material_selection(
                            &id,
                            index,
                            None,
                            self.active_attachments_mut(),
                        ),
                    _ => unreachable!("only material selection commands reach this branch"),
                };
                match result {
                    Ok(()) => {
                        if self.active_attachments() != before {
                            self.active_attachments_changed();
                            if self.recovery_edit.is_none()
                                && self.unsubmitted.is_none()
                                && runtime
                                    .unconfirmed_input_reservation()
                                    .is_some_and(|pending| {
                                        matches!(
                                            pending.source.as_ref(),
                                            Some(InputConsumption::Composer { .. })
                                        )
                                    })
                            {
                                self.report_unconfirmed_reservation(runtime)?;
                            }
                        }
                        self.write_current_material_selection(runtime)?;
                    }
                    Err(error) => self.problem(
                        runtime,
                        &cli_problem("cli.material_select_failed", &error.to_string()),
                    )?,
                }
            }
            MaterialCommand::Delete(id) => return self.delete_material(runtime, &id),
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn delete_material(
        &mut self,
        runtime: &mut SessionRuntime,
        id: &str,
    ) -> io::Result<OwnerAction<()>> {
        if self.unsubmitted.is_some()
            && self.unconfirmed_unsubmitted.is_some()
            && self.report_unconfirmed_reservation(runtime)?
        {
            return Ok(OwnerAction::Ignore);
        }
        let material_id = match resolve_cli_material_id(runtime, id) {
            Ok(material_id) => material_id,
            Err(error) => {
                self.problem(runtime, &cli_problem("cli.material_delete_failed", &error))?;
                return Ok(OwnerAction::Ignore);
            }
        };
        let original_len = self.active_attachments().len();
        if let Err(error) =
            runtime.select_input_material(&material_id, None, self.active_attachments_mut())
        {
            self.problem(
                runtime,
                &cli_problem("cli.material_delete_failed", &error.to_string()),
            )?;
            return Ok(OwnerAction::Ignore);
        }
        if self.active_attachments().len() != original_len {
            self.active_attachments_changed();
        }
        let Some(snapshot) = self.input_snapshot() else {
            writeln!(
                self.diagnostics,
                "Could not save the current input snapshot; the material was not deleted."
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        };
        match runtime.delete_input_material(&material_id, &snapshot) {
            Ok(crate::session::MaterialDeleteOutcome::Deleted) => {
                self.input_snapshot_saved(runtime)?;
                writeln!(self.diagnostics, "Deleted material {}.", terminal_text(id))?;
            }
            Ok(crate::session::MaterialDeleteOutcome::SelectionSaved {
                outcome_unknown,
                reason,
            }) => {
                self.input_snapshot_saved(runtime)?;
                let status = if outcome_unknown {
                    "the deletion outcome is unconfirmed"
                } else {
                    "deletion failed"
                };
                writeln!(
                    self.diagnostics,
                    "The material selection was cleared and saved, but {status}: {}",
                    terminal_text(&reason)
                )?;
            }
            Err(error) => {
                self.problem(runtime, &input_draft_save_problem(&error))?;
                writeln!(
                    self.diagnostics,
                    "The material was not deleted; its selection remains cleared in the current input."
                )?;
            }
        }
        self.write_current_material_selection(runtime)?;
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn write_current_material_selection(&mut self, runtime: &mut SessionRuntime) -> io::Result<()> {
        let materials = match runtime.input_materials() {
            Ok(materials) => materials,
            Err(error) => {
                self.problem(
                    runtime,
                    &cli_problem("cli.material_list_failed", &error.to_string()),
                )?;
                Vec::new()
            }
        };
        self.write_material_selection(&materials)
    }

    fn write_material_selection(
        &mut self,
        materials: &[codepursuit_storage::LocalInputMaterial],
    ) -> io::Result<()> {
        let selections = crate::input::indexed_material_selections(self.active_attachments())
            .filter_map(|(_, index, selection)| {
                selection.material_source().map(|(_, range)| {
                    (
                        index,
                        format!(
                            "{} {}",
                            selection.path().as_str(),
                            crate::input::material_selection_range_label(selection, materials)
                        ),
                        range.end - range.start,
                    )
                })
            })
            .collect::<Vec<_>>();
        let total: usize = selections.iter().map(|(_, _, bytes)| bytes).sum();
        writeln!(self.diagnostics, "Selected material: {total} bytes")?;
        for (index, label, bytes) in selections {
            writeln!(
                self.diagnostics,
                "  #{index} {} · {bytes} bytes",
                terminal_text(&label)
            )?;
        }
        Ok(())
    }

    fn active_attachments(&self) -> &[InputAttachmentSelection] {
        if let Some(edit) = &self.recovery_edit {
            &edit.attachments
        } else if let Some(unsubmitted) = &self.unsubmitted {
            &unsubmitted.attachments
        } else {
            &self.attachments
        }
    }

    fn active_attachments_mut(&mut self) -> &mut Vec<InputAttachmentSelection> {
        if let Some(edit) = &mut self.recovery_edit {
            &mut edit.attachments
        } else if let Some(unsubmitted) = &mut self.unsubmitted {
            &mut unsubmitted.attachments
        } else {
            &mut self.attachments
        }
    }

    fn image_action(
        &mut self,
        runtime: &mut SessionRuntime,
        command: Result<ImageCommand, String>,
    ) -> io::Result<OwnerAction<()>> {
        let command = match command {
            Ok(command) => command,
            Err(message) => {
                writeln!(self.diagnostics, "{}", terminal_text(&message))?;
                self.diagnostics.flush()?;
                return Ok(OwnerAction::Ignore);
            }
        };
        let index = match &command {
            ImageCommand::Preview(index)
            | ImageCommand::Reset(index)
            | ImageCommand::Transform { index, .. } => *index,
        };
        let Some(selected) = self.active_attachments().get(index).cloned() else {
            writeln!(
                self.diagnostics,
                "Attachment {} does not exist. Use /attach to list the selection.",
                index + 1
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        };

        if matches!(&command, ImageCommand::Preview(_)) {
            let (columns, rows) = crossterm::terminal::size().unwrap_or((80, 24));
            // Leave a column for the terminal's wrap behavior and room for the
            // preview metadata and next prompt. Each color cell holds two pixels.
            let max_width = u32::from(columns.saturating_sub(1).max(1));
            let max_height = u32::from(rows.saturating_sub(4).max(1)) * 2;
            match image::preview(runtime, &selected, max_width, max_height) {
                Ok(preview) => {
                    let source = match selected.fixed_image_source() {
                        Some((result, origin)) => format!(
                            "{} bytes · {}",
                            result.size_bytes(),
                            image::transform_label(origin)
                        ),
                        None => format!("{} bytes · original PNG", preview.source_bytes),
                    };
                    let no_color =
                        std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
                    writeln!(
                        self.diagnostics,
                        "Image {} · {} · {}×{} px · {}",
                        index + 1,
                        single_line_terminal_text(selected.path().as_str()),
                        preview.source_width,
                        preview.source_height,
                        source
                    )?;
                    writeln!(
                        self.diagnostics,
                        "Display: {}×{} pixels · {}",
                        preview.width,
                        preview.height,
                        if no_color { "grayscale" } else { "color" }
                    )?;
                    write_cli_image_preview(&mut *self.diagnostics, &preview, no_color)?;
                }
                Err(error) => writeln!(
                    self.diagnostics,
                    "Image preview failed: {}",
                    terminal_text(&error)
                )?,
            }
        } else {
            let result = match command {
                ImageCommand::Transform { crop, fit, .. } => {
                    image::transform(runtime, &selected, crop, fit)
                }
                ImageCommand::Reset(_) => image::reset(runtime, &selected),
                ImageCommand::Preview(_) => unreachable!(),
            };
            match result {
                Ok(selection) => {
                    let (_, origin) = selection
                        .fixed_image_source()
                        .expect("image operations return a fixed selection");
                    let message = format!(
                        "Image {} selected · {}×{} px · {}",
                        index + 1,
                        origin.result_width,
                        origin.result_height,
                        image::transform_label(origin)
                    );
                    if selection != selected {
                        self.active_attachments_mut()[index] = selection;
                        self.active_attachments_changed();
                        if self.recovery_edit.is_none()
                            && self.unsubmitted.is_none()
                            && runtime
                                .unconfirmed_input_reservation()
                                .is_some_and(|pending| {
                                    matches!(
                                        pending.source.as_ref(),
                                        Some(InputConsumption::Composer { .. })
                                    )
                                })
                        {
                            self.report_unconfirmed_reservation(runtime)?;
                        }
                    }
                    writeln!(self.diagnostics, "{message}")?;
                    let status = if self.recovery_edit.is_some() {
                        self.recovery_autosave.status()
                    } else {
                        self.composer_autosave.status()
                    };
                    match status {
                        ComposerAutosaveStatus::Pending { .. } => {
                            writeln!(self.diagnostics, "Selection pending autosave.")?;
                        }
                        ComposerAutosaveStatus::Failed { .. } => {
                            writeln!(
                                self.diagnostics,
                                "Autosave is paused; use /draft save to retry."
                            )?;
                        }
                        ComposerAutosaveStatus::Saved { .. }
                            if !self.composer_autosave_enabled()
                                && !self.recovery_autosave_enabled() =>
                        {
                            writeln!(self.diagnostics, "Selection is not saved.")?;
                        }
                        ComposerAutosaveStatus::Saved { .. } => {}
                    }
                }
                Err(error) => writeln!(
                    self.diagnostics,
                    "Image operation failed: {}",
                    terminal_text(&error)
                )?,
            }
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn attachment_action(
        &mut self,
        runtime: &mut SessionRuntime,
        command: AttachmentCommand,
    ) -> io::Result<OwnerAction<()>> {
        let mut changed = false;
        match command {
            AttachmentCommand::List => {
                writeln!(self.diagnostics, "Attachments in draft:")?;
                for line in crate::input::attachment_summary(runtime, self.active_attachments()) {
                    writeln!(self.diagnostics, "{}", single_line_terminal_text(&line))?;
                }
                self.write_draft_image_input_status(runtime)?;
            }
            AttachmentCommand::Attach(raw_path) => {
                let path = match interactive_attachment_path(&raw_path) {
                    Ok(path) => path,
                    Err(error) => {
                        self.problem(
                            runtime,
                            &cli_problem(
                                "cli.invalid_attachment_path",
                                &format!("cannot attach {raw_path:?}: {error}"),
                            ),
                        )?;
                        return Ok(OwnerAction::Ignore);
                    }
                };
                let selection = InputAttachmentSelection::whole_file(path.clone());
                if self.active_attachments().contains(&selection) {
                    writeln!(
                        self.diagnostics,
                        "Attachment already in draft: {}",
                        terminal_text(path.as_str())
                    )?;
                } else {
                    writeln!(
                        self.diagnostics,
                        "Attached: {}",
                        terminal_text(path.as_str())
                    )?;
                    self.active_attachments_mut().push(selection);
                    changed = true;
                }
                self.write_draft_image_input_status(runtime)?;
            }
            AttachmentCommand::AttachLines { range, path } => {
                let range = match parse_attachment_line_range(&range) {
                    Ok(range) => range,
                    Err(error) => {
                        self.problem(
                            runtime,
                            &cli_problem("cli.invalid_attachment_range", &error),
                        )?;
                        return Ok(OwnerAction::Ignore);
                    }
                };
                let path = match interactive_attachment_path(&path) {
                    Ok(path) => path,
                    Err(error) => {
                        self.problem(
                            runtime,
                            &cli_problem(
                                "cli.invalid_attachment_path",
                                &format!("cannot preview {path:?}: {error}"),
                            ),
                        )?;
                        return Ok(OwnerAction::Ignore);
                    }
                };
                let preview = match preview_attachment_lines(
                    runtime.workspace_handle().as_ref(),
                    &path,
                    range,
                ) {
                    Ok(preview) => preview,
                    Err(error) => {
                        self.problem(
                            runtime,
                            &cli_problem("cli.attachment_preview_failed", &error.to_string()),
                        )?;
                        return Ok(OwnerAction::Ignore);
                    }
                };
                let text = std::str::from_utf8(&preview.bytes)
                    .expect("range capture validates selected text as UTF-8");
                writeln!(
                    self.diagnostics,
                    "Preview: {} [L{}-L{}] · {} bytes",
                    terminal_text(path.as_str()),
                    range.start(),
                    range.end(),
                    preview.bytes.len()
                )?;
                write!(self.diagnostics, "{}", terminal_text(text))?;
                if !text.ends_with('\n') {
                    writeln!(self.diagnostics)?;
                }
                self.diagnostics.flush()?;
                let selection =
                    InputAttachmentSelection::lines(path.clone(), range, preview.digest);
                let attachments = self.active_attachments();
                let unchanged = attachments.last() == Some(&selection)
                    && attachments
                        .iter()
                        .filter(|candidate| {
                            candidate.path() == &path && candidate.line_range() == Some(range)
                        })
                        .count()
                        == 1;
                if !unchanged {
                    self.active_attachments_mut().retain(|candidate| {
                        !(candidate.path() == &path && candidate.line_range() == Some(range))
                    });
                    self.active_attachments_mut().push(selection);
                    changed = true;
                }
                self.write_draft_image_input_status(runtime)?;
            }
            AttachmentCommand::Detach(raw_path) => {
                let path = match interactive_attachment_path(&raw_path) {
                    Ok(path) => path,
                    Err(error) => {
                        self.problem(
                            runtime,
                            &cli_problem(
                                "cli.invalid_attachment_path",
                                &format!("cannot detach {raw_path:?}: {error}"),
                            ),
                        )?;
                        return Ok(OwnerAction::Ignore);
                    }
                };
                let original_len = self.active_attachments().len();
                self.active_attachments_mut()
                    .retain(|candidate| candidate.path() != &path);
                if self.active_attachments().len() != original_len {
                    changed = true;
                    writeln!(
                        self.diagnostics,
                        "Detached: {}",
                        terminal_text(path.as_str())
                    )?;
                } else {
                    writeln!(
                        self.diagnostics,
                        "Attachment not in draft: {}",
                        terminal_text(path.as_str())
                    )?;
                }
            }
        }
        if changed {
            self.active_attachments_changed();
            if self.recovery_edit.is_none()
                && self.unsubmitted.is_none()
                && runtime
                    .unconfirmed_input_reservation()
                    .is_some_and(|pending| {
                        matches!(
                            pending.source.as_ref(),
                            Some(InputConsumption::Composer { .. })
                        )
                    })
            {
                self.report_unconfirmed_reservation(runtime)?;
            }
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn write_draft_image_input_status(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        if crate::model_settings::anthropic_messages_target(
            runtime.current_descriptor().provider_target(),
        ) {
            writeln!(
                self.diagnostics,
                "{}",
                crate::model_settings::model_images_status(
                    crate::model_settings::anthropic_image_input_support(runtime)
                )
            )?;
        }
        Ok(())
    }

    fn interrupt(
        &mut self,
        runtime: &mut SessionRuntime,
        exit_after_interrupt: bool,
    ) -> io::Result<OwnerAction<()>> {
        self.approval_focus.clear();
        if self.coding_child_prompt.take().is_some() {
            self.coding_child_response_pending = false;
            self.last_prompt = None;
        }
        if self.models_loading {
            if exit_after_interrupt {
                self.exit = Some(RunExit::Interrupted);
                return Ok(OwnerAction::Exit);
            }
            return Ok(OwnerAction::CancelModelDiscovery);
        }
        self.cancel_changes_worker();
        self.clear_provider_activity();
        if self.review_preflight_active {
            if exit_after_interrupt {
                self.exit = Some(RunExit::Interrupted);
                return Ok(OwnerAction::Exit);
            }
            return Ok(command_action(
                runtime,
                RuntimeCommand::Interrupt {
                    command_id: command_id(runtime, "review-preflight-interrupt"),
                    expected_revision: runtime.projection().revision(),
                },
            ));
        }
        if !turn_in_progress(runtime) && !runtime.has_live_background_supervisors() {
            if exit_after_interrupt {
                self.exit = Some(RunExit::Interrupted);
                return Ok(OwnerAction::Exit);
            }
            self.problem(
                runtime,
                &cli_problem("cli.no_active_turn", "there is no active Turn to interrupt"),
            )?;
            return Ok(OwnerAction::Ignore);
        }
        if !turn_in_progress(runtime) {
            self.background_interrupt_pending = true;
        }
        self.pause_queue()?;
        self.exit_after_interrupt |= exit_after_interrupt;
        Ok(command_action(
            runtime,
            RuntimeCommand::Interrupt {
                command_id: command_id(runtime, "interrupt"),
                expected_revision: runtime.projection().revision(),
            },
        ))
    }

    fn finish_or_prompt(&mut self, runtime: &SessionRuntime) -> io::Result<OwnerControl> {
        if self.one_turn && self.last_input_failed {
            // A rejected command may leave no Turn to drive the usual exit path.
            if self.json && self.session_command {
                self.last_json_revision = Some(self.view.runtime.revision);
            }
            self.exit = Some(RunExit::Failed);
            return Ok(OwnerControl::Exit);
        }
        if runtime.compaction_in_progress() {
            return Ok(OwnerControl::Continue);
        }
        let turn = self.view.runtime.turn.as_ref();
        let blocked = turn.is_some_and(|turn| {
            !turn.pending_approvals.is_empty()
                || turn.pending_interaction.is_some()
                || matches!(
                    turn.state,
                    SnapshotTurnState::Committed
                        | SnapshotTurnState::Interrupted
                        | SnapshotTurnState::Failed
                        | SnapshotTurnState::RecoveryRequired
                )
        });
        if self.json && blocked && self.last_json_revision != Some(self.view.runtime.revision) {
            if !self.one_turn {
                write_cli_view(self.output, &self.view)?;
            }
            self.last_json_revision = Some(self.view.runtime.revision);
        }

        if self.exit == Some(RunExit::Failed)
            && !turn.is_some_and(|turn| turn.state == SnapshotTurnState::RecoveryRequired)
        {
            if !self.json
                && turn.is_some_and(|turn| turn.state == SnapshotTurnState::Failed)
                && self
                    .view
                    .current_attempt
                    .as_ref()
                    .is_some_and(|attempt| attempt.dispatch_not_started.is_some())
            {
                self.render_terminal_status_once(runtime)?;
            }
            return Ok(OwnerControl::Exit);
        }

        if self.unsubmitted.is_some()
            && self.interactive
            && !self.input_closed
            && !self.exit_after_interrupt
        {
            self.prompt(runtime)?;
            return Ok(OwnerControl::Continue);
        }

        if let Some(turn) = turn {
            // The owner publishes the approval before starting its automatic review.
            // Showing a manual prompt in that first update would also pause queued input.
            if self
                .view
                .permission_review
                .as_ref()
                .is_some_and(|review| review.status == crate::PermissionReviewStatusView::Pending)
                || (!turn.pending_approvals.is_empty() && runtime.auto_review_eligible())
            {
                return Ok(OwnerControl::Continue);
            }
            if !turn.pending_approvals.is_empty() {
                if !self.interactive || !self.interactive_approval || self.json || self.input_closed
                {
                    if !self.json {
                        self.write_problem(&approval_required_problem(runtime.permission_mode()))?;
                    }
                    self.exit = Some(RunExit::ActionRequired);
                    return Ok(OwnerControl::Exit);
                }
                self.prompt(runtime)?;
                return Ok(OwnerControl::Continue);
            }
            if turn.pending_interaction.is_some() {
                if !self.interactive || self.json || self.input_closed {
                    if !self.json {
                        self.write_problem(&action_required_problem(
                            "the Agent is waiting for a user answer",
                            InterfaceCauseClass::Conflict,
                        ))?;
                    }
                    self.exit = Some(RunExit::ActionRequired);
                    return Ok(OwnerControl::Exit);
                }
                self.prompt(runtime)?;
                return Ok(OwnerControl::Continue);
            }
            match turn.state {
                SnapshotTurnState::Committed => {
                    if self.exit_after_interrupt {
                        self.exit = Some(RunExit::Interrupted);
                        return Ok(OwnerControl::Exit);
                    }
                    if !self.follow_ups.is_empty() && !self.queue_paused {
                        return Ok(OwnerControl::Continue);
                    }
                    if self.one_turn
                        && runtime.has_live_background_supervisors()
                        && verification::pending(&self.view)
                    {
                        if !self.waiting_for_verification {
                            writeln!(
                                self.diagnostics,
                                "Waiting for background verification. Press Ctrl+C to cancel."
                            )?;
                            self.diagnostics.flush()?;
                            self.waiting_for_verification = true;
                        }
                        return Ok(OwnerControl::Continue);
                    }
                    if self.one_turn || self.input_closed {
                        self.exit = Some(
                            if self.follow_ups.is_empty()
                                && self.rejected_input.is_none()
                                && !self.last_input_failed
                            {
                                RunExit::Success
                            } else {
                                RunExit::Failed
                            },
                        );
                        return Ok(OwnerControl::Exit);
                    }
                }
                SnapshotTurnState::Interrupted => {
                    self.pause_queue()?;
                    if !self.json {
                        self.render_terminal_status_once(runtime)?;
                    }
                    if self.one_turn || self.exit_after_interrupt || self.input_closed {
                        self.exit = Some(RunExit::Interrupted);
                        return Ok(OwnerControl::Exit);
                    }
                }
                SnapshotTurnState::Failed => {
                    self.pause_queue()?;
                    if !self.json {
                        self.render_terminal_status_once(runtime)?;
                    }
                    if self.one_turn || self.input_closed {
                        self.exit = Some(RunExit::Failed);
                        return Ok(OwnerControl::Exit);
                    }
                }
                SnapshotTurnState::RecoveryRequired => {
                    if !self.json {
                        self.render_terminal_status_once(runtime)?;
                        self.write_problem(&action_required_problem(
                            "the Turn requires an explicit recovery decision",
                            InterfaceCauseClass::Recovery,
                        ))?;
                    }
                    self.exit = Some(RunExit::ActionRequired);
                    return Ok(OwnerControl::Exit);
                }
                SnapshotTurnState::Active
                | SnapshotTurnState::Interrupting
                | SnapshotTurnState::Committing => return Ok(OwnerControl::Continue),
            }
        }
        if self.input_closed {
            self.exit = Some(if self.rejected_input.is_some() || self.last_input_failed {
                RunExit::Failed
            } else {
                RunExit::Success
            });
            return Ok(OwnerControl::Exit);
        }
        if self.interactive && !self.one_turn {
            self.prompt(runtime)?;
        }
        Ok(OwnerControl::Continue)
    }

    fn pause_queue(&mut self) -> io::Result<()> {
        let was_paused = std::mem::replace(&mut self.queue_paused, true);
        if !self.follow_ups.is_empty() && !was_paused {
            writeln!(
                self.diagnostics,
                "Follow-ups paused. /queue to inspect, /queue send to continue, /queue clear to discard."
            )?;
            self.diagnostics.flush()?;
        }
        Ok(())
    }

    fn prompt(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        let revision = runtime.projection().revision();
        if self.unsubmitted.is_some() {
            if self.last_prompt != Some((revision, PromptKind::UnsubmittedGuidance)) {
                write!(self.diagnostics, "Editing unsubmitted guidance > ")?;
                self.last_prompt = Some((revision, PromptKind::UnsubmittedGuidance));
                self.diagnostics.flush()?;
            }
            return Ok(());
        }
        if self.recovery_edit_active()
            && let Some(edit) = &self.recovery_edit
        {
            if self.last_prompt != Some((revision, PromptKind::RecoveryEdit)) {
                write!(
                    self.diagnostics,
                    "Editing recovered {} > ",
                    terminal_text(&edit.recovery_id)
                )?;
                self.last_prompt = Some((revision, PromptKind::RecoveryEdit));
                self.diagnostics.flush()?;
            }
            return Ok(());
        }
        let turn = self.view.runtime.turn.as_ref();
        if let Some(target) = self.parent_target() {
            if self.approval_focus.is_shown(&target) {
                if self.last_prompt != Some((revision, PromptKind::Approval)) {
                    self.show_approval_entry(target)?;
                    self.last_prompt = Some((revision, PromptKind::Approval));
                }
                return Ok(());
            }
            writeln!(
                self.diagnostics,
                "{}",
                ui_text("Approval required", "需要审批")
            )?;
            self.write_approval_details(runtime, &target)?;
            self.show_approval_entry(target)?;
            self.last_prompt = Some((revision, PromptKind::Approval));
        } else if let Some(interaction) = turn.and_then(|turn| turn.pending_interaction.as_ref()) {
            if self.last_prompt == Some((revision, PromptKind::Answer)) {
                return Ok(());
            }
            writeln!(
                self.diagnostics,
                "{} {}",
                ui_text("Agent asks:", "待回答的问题"),
                terminal_text(&interaction.question)
            )?;
            if let Some(choices) = interaction.choices.as_ref() {
                for (index, choice) in choices.iter().enumerate() {
                    writeln!(
                        self.diagnostics,
                        "  {}. {}",
                        index + 1,
                        terminal_text(choice)
                    )?;
                }
            }
            writeln!(
                self.diagnostics,
                "{}",
                ui_text(
                    "Use /answer TEXT to send literal answer text, including slash commands; /interrupt stops the Turn and its supervised background tasks.",
                    "用 /answer 文本 原样回答，包括斜杠命令。/interrupt 中断本轮并停止受监督的后台任务。"
                )
            )?;
            write!(self.diagnostics, "{}", ui_text("Answer > ", "回答 > "))?;
            self.last_prompt = Some((revision, PromptKind::Answer));
        } else {
            if self.last_prompt == Some((revision, PromptKind::User)) {
                return Ok(());
            }
            write!(self.diagnostics, "{}", ui_text("You > ", "你 > "))?;
            self.last_prompt = Some((revision, PromptKind::User));
        }
        self.diagnostics.flush()
    }

    fn render_coding_child_prompt(&mut self, prompt: &CodingChildPrompt) -> io::Result<()> {
        let child = terminal_text(prompt.binding.child_session_id.as_str());
        writeln!(self.diagnostics, "Coding child {child} needs approval")?;
        approval::write_child_details(self.diagnostics, prompt)?;
        if self.coding_child_response_pending {
            writeln!(
                self.diagnostics,
                "Waiting for the coding child to accept the response."
            )?;
            self.diagnostics.flush()
        } else {
            self.show_approval_entry(approval::Target::Child(Box::new(prompt.binding.clone())))
        }
    }

    fn render_runtime_status(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        let turn = self
            .view
            .runtime
            .turn
            .as_ref()
            .map_or("idle", |turn| turn_state_label(turn.state));
        writeln!(
            self.diagnostics,
            "[session] revision={} cursor={} turn={turn}",
            self.view.runtime.revision.0, self.view.cursor.0
        )?;
        if let Some(codepursuit_protocol::TurnFailureReason::ToolFeedbackLimit { limit }) =
            self.view.runtime.current_turn_failure_reason
        {
            writeln!(
                self.diagnostics,
                "  local stop reason: tool feedback limit after {limit} consecutive failed after-edit batches; send a new message to start another Turn."
            )?;
        }
        if let Some(config) = self.local_config_display.as_ref() {
            writeln!(
                self.diagnostics,
                "  configuration path={} selected_by={}",
                terminal_text(&config.config_path.display().to_string()),
                terminal_text(&config.config_source),
            )?;
            writeln!(
                self.diagnostics,
                "  workspace={}",
                terminal_text(&config.workspace_root.display().to_string()),
            )?;
        }
        writeln!(self.diagnostics, "  rules and Skills:")?;
        for line in crate::skills::instruction_status_lines(&runtime.instruction_status()) {
            writeln!(self.diagnostics, "    {line}")?;
        }
        let descriptor = runtime.current_descriptor();
        let target = descriptor.provider_target();
        let language = runtime
            .response_language()
            .map_err(|error| io::Error::other(error.to_string()))?;
        let saved = SessionDisplaySettings::from_descriptor(descriptor, language);
        writeln!(
            self.diagnostics,
            "  model={}/{} source=saved Session settings",
            terminal_text(target.provider_kind().as_str()),
            terminal_text(target.model().as_str()),
        )?;
        writeln!(
            self.diagnostics,
            "  api_surface={} api_revision={} account_profile={}",
            single_line_terminal_text(target.api_surface().name()),
            single_line_terminal_text(target.api_surface().revision()),
            single_line_terminal_text(&crate::model_settings::account_profile_label(
                target.account_profile()
            )),
        )?;
        if let Some(config) = self.local_config_display.as_ref() {
            writeln!(
                self.diagnostics,
                "  loaded configuration model={}",
                single_line_terminal_text(&config.loaded_model),
            )?;
            if config.loaded_model != target.model().as_str() {
                writeln!(
                    self.diagnostics,
                    "  This Session uses its saved model. Use /model ID to change the Session model without changing the configuration."
                )?;
            }
        }
        writeln!(
            self.diagnostics,
            "  native_reasoning_effort={} source=saved Session settings",
            single_line_terminal_text(crate::model_settings::effort_selection_display(
                saved.reasoning_effort.as_deref()
            )),
        )?;
        if let Some(config) = self.local_config_display.as_ref() {
            writeln!(
                self.diagnostics,
                "  loaded configuration native_reasoning_effort={}",
                single_line_terminal_text(crate::model_settings::effort_selection_display(
                    config.loaded_settings.reasoning_effort.as_deref()
                )),
            )?;
            if config.loaded_settings.reasoning_effort != saved.reasoning_effort {
                writeln!(
                    self.diagnostics,
                    "  This Session uses its saved reasoning effort. Use /effort to change the Session setting."
                )?;
            }
        }
        if target.provider_kind().as_str() == "openai" && target.api_surface().name() == "responses"
        {
            writeln!(
                self.diagnostics,
                "  requested_service_tier={} source=saved Session settings",
                saved.service_tier.as_deref().unwrap_or("not specified")
            )?;
            if let Some(config) = self.local_config_display.as_ref() {
                writeln!(
                    self.diagnostics,
                    "  loaded configuration service_tier={}",
                    config
                        .loaded_settings
                        .service_tier
                        .as_deref()
                        .unwrap_or("not specified")
                )?;
            }
            if let Some(attempt) = self.view.current_attempt.as_ref() {
                writeln!(
                    self.diagnostics,
                    "  actual_service_tier={} attempt={}",
                    attempt.service_tier_status(),
                    terminal_text(attempt.attempt_id.as_str())
                )?;
            }
            writeln!(
                self.diagnostics,
                "  Service tier pricing: https://openai.com/api/pricing/"
            )?;
        }
        if target.provider_kind().as_str() == "anthropic" {
            writeln!(
                self.diagnostics,
                "  requested_anthropic_speed={} source=saved Session settings",
                saved.anthropic_speed.as_deref().unwrap_or("not specified")
            )?;
            if let Some(config) = self.local_config_display.as_ref() {
                writeln!(
                    self.diagnostics,
                    "  loaded configuration anthropic_speed={}",
                    config
                        .loaded_settings
                        .anthropic_speed
                        .as_deref()
                        .unwrap_or("not specified")
                )?;
            }
            if let Some(attempt) = self.view.current_attempt.as_ref() {
                writeln!(
                    self.diagnostics,
                    "  actual_speed={} attempt={}",
                    attempt.speed_status(),
                    terminal_text(attempt.attempt_id.as_str())
                )?;
            }
            writeln!(
                self.diagnostics,
                "  Speed pricing: https://platform.claude.com/docs/en/about-claude/pricing"
            )?;
            writeln!(
                self.diagnostics,
                "  anthropic_thinking={} source=saved Session settings",
                single_line_terminal_text(
                    &crate::model_settings::anthropic_thinking_selection_display(
                        saved.anthropic_thinking.as_ref()
                    )
                ),
            )?;
            if let Some(config) = self.local_config_display.as_ref() {
                writeln!(
                    self.diagnostics,
                    "  loaded configuration anthropic_thinking={}",
                    single_line_terminal_text(
                        &crate::model_settings::anthropic_thinking_selection_display(
                            config.loaded_settings.anthropic_thinking.as_ref()
                        )
                    )
                )?;
                if config.loaded_settings.anthropic_thinking != saved.anthropic_thinking {
                    writeln!(
                        self.diagnostics,
                        "  This Session uses its saved thinking selection. Use /thinking to change the Session setting."
                    )?;
                }
            }
        } else if target.provider_kind().as_str() == "gemini" {
            writeln!(
                self.diagnostics,
                "  gemini_thinking={} source=saved Session settings",
                single_line_terminal_text(
                    &crate::model_settings::gemini_thinking_selection_display(
                        saved.gemini_thinking.as_ref()
                    )
                ),
            )?;
            if let Some(config) = self.local_config_display.as_ref() {
                writeln!(
                    self.diagnostics,
                    "  loaded configuration gemini_thinking={}",
                    single_line_terminal_text(
                        &crate::model_settings::gemini_thinking_selection_display(
                            config.loaded_settings.gemini_thinking.as_ref()
                        )
                    )
                )?;
                if config.loaded_settings.gemini_thinking != saved.gemini_thinking {
                    writeln!(
                        self.diagnostics,
                        "  This Session uses its saved thinking selection. Use /thinking to change the Session setting."
                    )?;
                }
            }
        }
        writeln!(
            self.diagnostics,
            "  reply language={}",
            crate::model_settings::response_language_display(language),
        )?;
        if let Some(config) = self.local_config_display.as_ref() {
            writeln!(
                self.diagnostics,
                "  loaded configuration reply language={}",
                crate::model_settings::response_language_display(
                    config.loaded_settings.response_language
                )
            )?;
            if config.loaded_settings.response_language != saved.response_language {
                writeln!(
                    self.diagnostics,
                    "  This Session uses its saved reply language. Use /language to change the Session setting."
                )?;
            }
        }
        if crate::model_settings::anthropic_messages_target(
            runtime.current_descriptor().provider_target(),
        ) {
            writeln!(
                self.diagnostics,
                "  {}",
                crate::model_settings::model_images_status(
                    crate::model_settings::anthropic_image_input_support(runtime)
                )
            )?;
        }
        if runtime.turn_edits_allowed() {
            writeln!(
                self.diagnostics,
                "  grant=workspace file creation, editing, and deletion for this request; commands still need approval"
            )?;
        }
        if let Some(attempt) = self.view.current_attempt.as_ref() {
            if let Some(outcome) = attempt.outcome {
                writeln!(
                    self.diagnostics,
                    "  attempt={} outcome={}",
                    terminal_text(attempt.attempt_id.as_str()),
                    attempt_outcome_label(outcome)
                )?;
            } else if attempt.dispatch_not_started.is_none()
                && self.view.runtime.turn.as_ref().is_some_and(|turn| {
                    matches!(
                        turn.state,
                        SnapshotTurnState::Active
                            | SnapshotTurnState::Interrupting
                            | SnapshotTurnState::Committing
                    )
                })
            {
                writeln!(
                    self.diagnostics,
                    "  attempt={} outcome=active",
                    terminal_text(attempt.attempt_id.as_str())
                )?;
            } else {
                writeln!(
                    self.diagnostics,
                    "  attempt={}",
                    terminal_text(attempt.attempt_id.as_str())
                )?;
            }
            if let Some(cause) = attempt.terminal_cause.as_ref() {
                writeln!(
                    self.diagnostics,
                    "  cause={}",
                    terminal_text(&cause.summary())
                )?;
                writeln!(
                    self.diagnostics,
                    "  next: {}",
                    terminal_text(&self.view.provider_guidance(cause))
                )?;
            }
            if let Some(summary) = attempt.retry_plan_summary() {
                writeln!(self.diagnostics, "  {summary}")?;
            } else if let Some(not_before) = attempt.retry_not_before_unix_ms {
                writeln!(
                    self.diagnostics,
                    "  Provider recommends no earlier than {}",
                    crate::view::retry_time_utc(not_before)
                )?;
            }
            if let Some(rejection) = attempt.response_rejection {
                writeln!(
                    self.diagnostics,
                    "  local rejection: {}",
                    crate::view::response_rejection_summary(rejection)
                )?;
                writeln!(
                    self.diagnostics,
                    "  next: {}",
                    crate::view::response_rejection_guidance(rejection)
                )?;
            }
            if let Some((summary, guidance)) = self.view.current_dispatch_not_started_details() {
                writeln!(self.diagnostics, "  {}", terminal_text(&summary))?;
                writeln!(self.diagnostics, "  next: {guidance}")?;
            }
            for diagnostic in &attempt.diagnostics {
                writeln!(
                    self.diagnostics,
                    "  diagnostic: {} (disposition={:?})",
                    terminal_text(&diagnostic.human_summary()),
                    diagnostic.disposition
                )?;
            }
        }
        for attempt in &self.view.previous_provider_retries {
            if let Some(speed) = &attempt.actual_speed {
                writeln!(
                    self.diagnostics,
                    "  actual_speed={speed} attempt={}",
                    terminal_text(attempt.attempt_id.as_str())
                )?;
            }
            if let Some(tier) = &attempt.actual_service_tier {
                writeln!(
                    self.diagnostics,
                    "  actual_service_tier={tier} attempt={}",
                    terminal_text(attempt.attempt_id.as_str())
                )?;
            }
            writeln!(
                self.diagnostics,
                "  previous attempt={} outcome=failed",
                terminal_text(attempt.attempt_id.as_str())
            )?;
            if let Some(cause) = attempt.terminal_cause.as_ref() {
                writeln!(
                    self.diagnostics,
                    "  cause={}",
                    terminal_text(&cause.summary())
                )?;
            }
            if let Some(summary) = attempt.retry_plan_summary() {
                writeln!(self.diagnostics, "  {summary}")?;
            }
            if attempt.usage.is_empty() {
                writeln!(self.diagnostics, "  request usage was not reported")?;
            } else {
                render_latest_request_usage(self.diagnostics, &attempt.usage)?;
            }
        }
        for attempt in &self.view.previous_provider_continuations {
            if let Some(speed) = &attempt.actual_speed {
                writeln!(
                    self.diagnostics,
                    "  actual_speed={speed} attempt={}",
                    terminal_text(attempt.attempt_id.as_str())
                )?;
            }
            if let Some(tier) = &attempt.actual_service_tier {
                writeln!(
                    self.diagnostics,
                    "  actual_service_tier={tier} attempt={}",
                    terminal_text(attempt.attempt_id.as_str())
                )?;
            }
            writeln!(
                self.diagnostics,
                "  previous continuation attempt={} outcome={}",
                terminal_text(attempt.attempt_id.as_str()),
                attempt.outcome.map_or("unsettled", attempt_outcome_label)
            )?;
            if let Some(cause) = attempt.terminal_cause.as_ref() {
                writeln!(
                    self.diagnostics,
                    "  cause={}",
                    terminal_text(&cause.summary())
                )?;
            }
            if attempt.usage.is_empty() {
                writeln!(self.diagnostics, "  request usage was not reported")?;
            } else {
                render_latest_request_usage(self.diagnostics, &attempt.usage)?;
            }
        }
        if let Some(context) = self.view.last_context.as_ref() {
            let kind = match context.kind {
                ContextDispatchKindView::Turn => "turn",
                ContextDispatchKindView::Compaction => "compaction",
            };
            let state = if context.active { "active" } else { "complete" };
            writeln!(
                self.diagnostics,
                "  context={kind}/{state} compiled_bytes={} byte_fallback_bytes={}",
                context.compiled_bytes, context.budget_bytes
            )?;
            if let Some(assessment) = context.budget_assessment.as_ref() {
                write!(
                    self.diagnostics,
                    "  context budget estimate={} tokens",
                    assessment.estimated_tokens
                )?;
                write!(
                    self.diagnostics,
                    " estimate_source={} estimate_error={} window_tokens={}",
                    terminal_text(assessment.estimate_label()),
                    assessment.estimate_error(),
                    assessment
                        .context_window_tokens
                        .map_or_else(|| "unknown".to_owned(), |v| v.to_string())
                )?;
                if let (Some(prefix), Some(local)) = (
                    assessment.measured_prefix_tokens,
                    assessment.local_estimate_tokens,
                ) {
                    write!(
                        self.diagnostics,
                        " measured_prefix_tokens={prefix} local_estimate_tokens={local}"
                    )?;
                }
                if let Some(threshold) = assessment.input_threshold {
                    write!(self.diagnostics, " input_threshold={threshold}")?;
                }
                if let Some(ceiling) = assessment.input_ceiling {
                    write!(self.diagnostics, " input_ceiling={ceiling}")?;
                } else {
                    write!(
                        self.diagnostics,
                        " input_ceiling=unknown (byte fallback, check model_limits)"
                    )?;
                }
                if let Some(reserve) = assessment.output_reserve {
                    write!(
                        self.diagnostics,
                        " output_reserve={reserve} ({})",
                        assessment.reserve_source
                    )?;
                } else {
                    write!(
                        self.diagnostics,
                        " output_reserve=unknown ({})",
                        assessment.reserve_source
                    )?;
                }
                if let Some(source) = assessment.limit_source.as_deref() {
                    write!(self.diagnostics, " limits_source={source}")?;
                } else {
                    write!(self.diagnostics, " limits_source=unknown")?;
                }
                if assessment.opaque_proxy_tokens > 0 {
                    write!(
                        self.diagnostics,
                        " opaque_proxy_tokens={}",
                        assessment.opaque_proxy_tokens
                    )?;
                }
                if assessment.images_unestimated {
                    write!(self.diagnostics, " images=unestimated")?;
                }
                writeln!(self.diagnostics)?;
                if let (Some(request), Some(limit)) =
                    (assessment.request_bytes, assessment.transport_limit_bytes)
                {
                    writeln!(
                        self.diagnostics,
                        "  request_bytes={request} transport_limit_bytes={limit} image_limit_bytes={} text_item_limit_bytes={} response_replay_limit_bytes={}",
                        assessment.image_limit_bytes,
                        assessment.text_item_limit_bytes,
                        assessment.replay_limit_bytes
                    )?;
                    if let (Some(text), Some(replay)) =
                        (assessment.assistant_text_bytes, assessment.replay_bytes)
                    {
                        writeln!(
                            self.diagnostics,
                            "  assistant_text_bytes={text} response_replay_bytes={replay}"
                        )?;
                    }
                }
            }
            if context.image_bytes > 0 {
                writeln!(
                    self.diagnostics,
                    "  context image_bytes={}",
                    context.image_bytes
                )?;
            }
            render_latest_request_usage(self.diagnostics, &context.usage)?;
        } else if let Some(attempt) = &self.view.current_attempt
            && attempt.attempt_id != crate::rewind::rewind_attempt_id(&self.view.session_id)
        {
            // The request context is in-memory; durable usage survives reopen.
            render_latest_request_usage(self.diagnostics, &attempt.usage)?;
        }
        self.render_provider_activity_status(Instant::now())?;
        if self.view.runtime.turn.as_ref().is_some_and(|turn| {
            matches!(
                turn.state,
                SnapshotTurnState::Interrupted
                    | SnapshotTurnState::Failed
                    | SnapshotTurnState::RecoveryRequired
            )
        }) {
            render_terminal_tool_summary(&mut *self.diagnostics, &self.view)?;
        }
        if self.view.runtime.turn.as_ref().is_some_and(|turn| {
            matches!(
                turn.state,
                SnapshotTurnState::Interrupted
                    | SnapshotTurnState::Failed
                    | SnapshotTurnState::RecoveryRequired
            )
        }) {
            self.last_terminal_status = Some(self.view.runtime.revision);
        }
        self.diagnostics.flush()
    }

    fn render_model_usage_status(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        let projection = runtime.projection();
        let usage = crate::usage::snapshot(
            projection.session_id(),
            projection.current_turn().map(|turn| turn.id()),
            runtime.records(),
        );
        writeln!(self.diagnostics, "Usage snapshot: this /status request")?;
        for section in usage.sections() {
            writeln!(self.diagnostics, "  {}", section.title)?;
            for row in section.rows {
                writeln!(self.diagnostics, "    {}: {}", row.label, row.value)?;
            }
        }
        self.diagnostics.flush()
    }

    fn render_mcp_status(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        render_service_status_lines(&mut *self.diagnostics, &runtime.mcp_status())
    }

    fn render_terminal_status_once(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        if self.last_terminal_status != Some(self.view.runtime.revision) {
            self.render_runtime_status(runtime)?;
        }
        Ok(())
    }

    fn activity(&mut self, phase: &'static str) -> io::Result<()> {
        if self.last_activity.is_none() {
            writeln!(self.diagnostics, "{}", ui_text("Working", "处理中"))?;
            self.last_activity = Some(phase);
            return self.diagnostics.flush();
        }
        // Assistant text, Tool rows, and terminal results carry the useful
        // detail. Keep only a genuinely distinct response/compaction marker;
        // the short lifecycle phases otherwise repeat once per model attempt.
        if self.last_activity == Some(phase)
            || !matches!(phase, "receiving response" | "compacting context")
        {
            return Ok(());
        }
        writeln!(self.diagnostics, "Working · {phase}")?;
        self.last_activity = Some(phase);
        self.diagnostics.flush()
    }

    fn render_provider_activity_status(&mut self, now: Instant) -> io::Result<()> {
        if let Some(line) = self.provider_activity_status_line(now) {
            writeln!(self.diagnostics, "  activity: {line}")?;
        }
        Ok(())
    }

    fn sync_permission_review_notice(&mut self) -> io::Result<()> {
        let Some(review) = self.view.permission_review.as_ref() else {
            return Ok(());
        };
        let key = (review.intent_digest.clone(), review.status);
        if self.last_permission_review.as_ref() == Some(&key) {
            return Ok(());
        }
        self.last_permission_review = Some(key);
        if self.json {
            // Review state is an in-memory owner fact and may change without
            // advancing the durable cursor; make each status visible to JSON
            // consumers exactly once.
            self.last_json_revision = None;
            return Ok(());
        }
        let operation = terminal_text(&review.operation);
        let usage = review
            .usage
            .last()
            .map(permission_review_usage)
            .unwrap_or_else(|| "usage not reported".to_owned());
        match review.status {
            crate::PermissionReviewStatusView::Pending => {
                writeln!(
                    self.diagnostics,
                    "Automatic permission review in progress: {operation}"
                )?;
            }
            crate::PermissionReviewStatusView::Allowed => {
                writeln!(
                    self.diagnostics,
                    "Automatic permission review allowed: {operation} ({usage}){}",
                    review
                        .reason
                        .as_deref()
                        .map(|reason| format!(" · {}", terminal_text(reason)))
                        .unwrap_or_default()
                )?;
            }
            crate::PermissionReviewStatusView::Denied => {
                writeln!(
                    self.diagnostics,
                    "Automatic permission review denied: {operation}; manual approval remains available ({usage})"
                )?;
                if let Some(reason) = &review.reason {
                    writeln!(self.diagnostics, "  review note: {}", terminal_text(reason))?;
                }
            }
            crate::PermissionReviewStatusView::Uncertain => {
                writeln!(
                    self.diagnostics,
                    "Automatic permission review uncertain: {operation}; manual approval remains available ({usage})"
                )?;
                if let Some(reason) = &review.reason {
                    writeln!(self.diagnostics, "  review note: {}", terminal_text(reason))?;
                }
            }
            crate::PermissionReviewStatusView::Cancelled => {
                writeln!(
                    self.diagnostics,
                    "Automatic permission review cancelled: {operation}"
                )?;
            }
        }
        self.diagnostics.flush()
    }
}

fn latest_context_usage(usage: &[crate::ProviderUsageView]) -> Option<&crate::ProviderUsageView> {
    usage
        .iter()
        .rev()
        .find(|usage| usage.finality == UsageFinalityView::Final)
        .or_else(|| usage.last())
}

fn render_latest_request_usage(
    output: &mut dyn Write,
    usage: &[crate::ProviderUsageView],
) -> io::Result<()> {
    let Some(usage) = latest_context_usage(usage) else {
        return writeln!(output, "  latest_request_usage no usage recorded");
    };
    write!(
        output,
        "  latest_request_usage source={} finality={}",
        usage_source_label(usage.source),
        usage_finality_label(usage.finality)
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

fn usage_source_label(source: UsageSourceView) -> &'static str {
    match source {
        UsageSourceView::ProviderReported => "provider-reported",
        UsageSourceView::LocalEstimate => "local-estimate",
    }
}

fn usage_finality_label(finality: UsageFinalityView) -> &'static str {
    match finality {
        UsageFinalityView::Provisional => "provisional",
        UsageFinalityView::Final => "final",
    }
}

fn permission_review_usage(usage: &crate::ProviderUsageView) -> String {
    let mut parts = Vec::new();
    if let Some(input) = usage.input_tokens {
        parts.push(format!("input {input}"));
    }
    if let Some(output) = usage.output_tokens {
        parts.push(format!("output {output}"));
    }
    if let Some(creation) = usage.cache_creation_input_tokens {
        parts.push(format!("cache creation {creation}"));
    }
    if let Some(read) = usage.cached_input_tokens {
        parts.push(format!("cache read {read}"));
    }
    if let Some(total) = usage.total_tokens {
        parts.push(format!("total {total}"));
    }
    if parts.is_empty() {
        "usage reported without token counts".to_owned()
    } else {
        parts.join(", ")
    }
}

fn render_managed_edit_preview(
    diagnostics: &mut dyn Write,
    runtime: &SessionRuntime,
    tool_view: &ToolView,
) -> io::Result<bool> {
    let tool_call = runtime
        .projection()
        .current_turn()
        .expect("a turn-scoped edit approval has an active Turn")
        .attempts()
        .iter()
        .find(|attempt| attempt.id() == &tool_view.attempt_id)
        .expect("a pending edit approval has its canonical Model attempt")
        .tool_calls()
        .iter()
        .find(|tool_call| tool_call.tool_call_id() == &tool_view.tool_call_id)
        .expect("a pending edit approval has its canonical Tool call");
    if let Some(diff) = crate::changes::pending_integration_diff(runtime, tool_call) {
        render_preview_text(diagnostics, "integration", &diff.join("\n"))?;
        return Ok(true);
    }
    let proposal = tool_call.proposal();
    if !matches!(
        proposal.name(),
        WORKSPACE_WRITE_OPERATION
            | WORKSPACE_PATCH_OPERATION
            | WORKSPACE_DELETE_OPERATION
            | WORKSPACE_MOVE_OPERATION
    ) {
        return Ok(false);
    }
    let arguments: serde_json::Value = serde_json::from_str(proposal.finalized_arguments())
        .expect("a planned managed edit has valid JSON arguments");
    let text = |key: &str| {
        arguments[key]
            .as_str()
            .expect("the managed planner validated this edit field")
    };
    if proposal.name() == WORKSPACE_MOVE_OPERATION {
        writeln!(diagnostics, "  source: {}", terminal_text(text("source")))?;
        writeln!(
            diagnostics,
            "  destination: {}",
            terminal_text(text("destination"))
        )?;
        writeln!(diagnostics, "  change: atomic no-overwrite file move")?;
        writeln!(
            diagnostics,
            "  the move preserves the source inode and ordinary permissions"
        )?;
        return Ok(true);
    }
    writeln!(diagnostics, "  file: {}", terminal_text(text("path")))?;
    if proposal.name() == WORKSPACE_DELETE_OPERATION {
        writeln!(diagnostics, "  change: delete file")?;
        writeln!(
            diagnostics,
            "  retained original bytes are available for managed rewind"
        )?;
    } else if proposal.name() == WORKSPACE_PATCH_OPERATION {
        let edits = arguments["edits"]
            .as_array()
            .expect("the managed planner validated patch edits");
        writeln!(
            diagnostics,
            "  change: replace exact text ({} edits)",
            edits.len()
        )?;
        for (index, edit) in edits.iter().enumerate() {
            let old_text = edit["old_text"]
                .as_str()
                .expect("the managed planner validated patch old_text");
            let new_text = edit["new_text"]
                .as_str()
                .expect("the managed planner validated patch new_text");
            render_preview_text(
                diagnostics,
                &format!("edit {} replace this exact text", index + 1),
                old_text,
            )?;
            render_preview_text(diagnostics, "with", new_text)?;
        }
    } else {
        writeln!(diagnostics, "  change: write file")?;
        render_preview_text(diagnostics, "contents", text("content"))?;
    }
    Ok(true)
}

fn render_preview_text(diagnostics: &mut dyn Write, label: &str, text: &str) -> io::Result<()> {
    writeln!(diagnostics, "  {label}:")?;
    if text.is_empty() {
        writeln!(diagnostics, "    (empty)")?;
    } else {
        for line in text.split('\n') {
            writeln!(diagnostics, "    {}", terminal_text(line))?;
        }
    }
    Ok(())
}

fn task_plan_for_item<'a>(
    item: &ProductViewItem,
    plan: Option<&'a crate::TaskPlanView>,
) -> Option<&'a crate::TaskPlanView> {
    let ProductViewContent::Tool(tool) = &item.content else {
        return None;
    };
    if tool.operation != crate::TASK_PLAN_OPERATION || tool.state != ToolViewState::Succeeded {
        return None;
    }
    plan.filter(|plan| {
        plan.turn_id == tool.turn_id
            && plan.attempt_id == tool.attempt_id
            && plan.tool_call_id == tool.tool_call_id
    })
}

fn plan_has_same_content(previous: &crate::TaskPlanView, current: &crate::TaskPlanView) -> bool {
    previous.turn_id == current.turn_id
        && previous.explanation == current.explanation
        && previous.steps.len() == current.steps.len()
        && previous
            .steps
            .iter()
            .zip(&current.steps)
            .all(|(previous, current)| previous.description == current.description)
}

fn render_review_item(diagnostics: &mut dyn Write, review: &crate::ReviewView) -> io::Result<()> {
    let metrics = crate::review::outcome_metrics(review.result.as_ref());
    let base = if review.resolved_head.is_some() {
        String::new()
    } else {
        format!(
            " · base={}",
            terminal_text(review.resolved_base.as_deref().unwrap_or("none"))
        )
    };
    writeln!(
        diagnostics,
        "[review {:?}] {} · workspace={} · scope={}{base} · paths={} · child={} · provider/model={}/{}",
        review.state,
        terminal_text(&review.target),
        terminal_text(review.workspace_id.as_str()),
        terminal_text(&review.scope),
        crate::review::coverage_display::selection(review),
        terminal_text(review.child_session_id.as_str()),
        terminal_text(&review.provider),
        terminal_text(&review.model),
    )?;
    let summary = crate::review::review_summary(review.result.as_ref());
    for (index, line) in summary.split('\n').enumerate() {
        if index == 0 {
            writeln!(diagnostics, "  summary: {}", terminal_text(line))?;
        } else {
            writeln!(diagnostics, "    {}", terminal_text(line))?;
        }
    }
    if review.branch.is_some() {
        writeln!(
            diagnostics,
            "  Check current refs: /review --status {}",
            terminal_text(review.child_session_id.as_str()),
        )?;
    }
    if let Some(lines) = crate::review::coverage_display::review_lines(review) {
        for line in lines {
            writeln!(diagnostics, "  {line}")?;
        }
    }
    writeln!(
        diagnostics,
        "  observed: requests={} · usage={}",
        metrics.0, metrics.1
    )?;
    Ok(())
}

fn cli_image_pixel(preview: &PngPreview, x: u32, y: u32) -> [u8; 3] {
    let offset = ((y as usize * preview.width as usize) + x as usize) * 4;
    let pixel = &preview.rgba[offset..offset + 4];
    let alpha = u32::from(pixel[3]);
    let checker = if (x / 4 + y / 4).is_multiple_of(2) {
        192
    } else {
        112
    };
    let composite = |component: u8| {
        ((u32::from(component) * alpha + checker * (255 - alpha) + 127) / 255) as u8
    };
    [
        composite(pixel[0]),
        composite(pixel[1]),
        composite(pixel[2]),
    ]
}

fn write_cli_image_preview(
    output: &mut dyn Write,
    preview: &PngPreview,
    no_color: bool,
) -> io::Result<()> {
    const GRAYSCALE: &[u8] = b" .:-=+*#%@";
    for row in 0..preview.height.div_ceil(2) {
        for x in 0..preview.width {
            let upper = cli_image_pixel(preview, x, row * 2);
            let lower = if row * 2 + 1 < preview.height {
                cli_image_pixel(preview, x, row * 2 + 1)
            } else {
                let checker = if (x / 4 + (row * 2 + 1) / 4) % 2 == 0 {
                    192
                } else {
                    112
                };
                [checker; 3]
            };
            if no_color {
                let brightness = |rgb: [u8; 3]| {
                    (54 * u32::from(rgb[0]) + 183 * u32::from(rgb[1]) + 19 * u32::from(rgb[2]))
                        / 256
                };
                let value = if row * 2 + 1 < preview.height {
                    (brightness(upper) + brightness(lower)) / 2
                } else {
                    brightness(upper)
                };
                write!(
                    output,
                    "{}",
                    GRAYSCALE[value as usize * (GRAYSCALE.len() - 1) / 255] as char
                )?;
            } else {
                write!(
                    output,
                    "\x1b[38;2;{};{};{};48;2;{};{};{}m▀",
                    upper[0], upper[1], upper[2], lower[0], lower[1], lower[2]
                )?;
            }
        }
        if !no_color {
            write!(output, "\x1b[0m")?;
        }
        writeln!(output)?;
    }
    Ok(())
}

fn cli_history_image_origin(origin: &crate::InputImageOriginView) -> String {
    let mut parts = vec![format!(
        "original {}×{}",
        origin.original_width, origin.original_height
    )];
    if let Some(crate::InputImageTransformView::V1 { crop, fit }) = origin.transform {
        if let Some(crop) = crop {
            parts.push(format!(
                "crop {},{} {}×{}",
                crop.x, crop.y, crop.width, crop.height
            ));
        }
        if let Some(fit) = fit {
            parts.push(format!("fit {}×{}", fit.max_width, fit.max_height));
        }
        parts.push(format!(
            "result {}×{}",
            origin.result_width, origin.result_height
        ));
    } else {
        parts.push("retained original PNG".to_owned());
    }
    parts.join(" → ")
}

fn render_user_item(
    diagnostics: &mut dyn Write,
    text: &str,
    attachments: &[crate::InputAttachmentView],
    show_body: bool,
) -> io::Result<()> {
    if show_body {
        writeln!(diagnostics, "You > {}", terminal_text(text))?;
    }
    for attachment in attachments {
        let range = match (attachment.line_start, attachment.line_end) {
            (Some(start), Some(end)) => format!(" [L{start}-L{end}]"),
            (None, None) => String::new(),
            _ => unreachable!("accepted attachment range endpoints are paired"),
        };
        let provenance = attachment
            .image_origin
            .as_ref()
            .map(|origin| format!(" · {}", cli_history_image_origin(origin)))
            .unwrap_or_default();
        writeln!(
            diagnostics,
            "  attachment: {}{} · {} · {} B{}",
            terminal_text(&attachment.path),
            range,
            terminal_text(&attachment.media_type),
            attachment.size_bytes,
            provenance
        )?;
    }
    Ok(())
}

fn render_item(
    output: &mut dyn Write,
    diagnostics: &mut dyn Write,
    item: &ProductViewItem,
    active_turn_id: Option<&TurnId>,
    plan: Option<&crate::TaskPlanView>,
    previous_plan: Option<&crate::TaskPlanView>,
    show_tool_detail: bool,
) -> io::Result<()> {
    match &item.content {
        ProductViewContent::User {
            text, attachments, ..
        } => {
            render_user_item(diagnostics, text, attachments, true)?;
        }
        ProductViewContent::Assistant { text, .. } => {
            writeln!(output, "Agent > {}", terminal_text(text))?;
            output.flush()?;
        }
        ProductViewContent::ProviderObservation {
            turn_id,
            attempt_id,
            items,
            omitted_items,
            omitted_bytes,
        } => {
            writeln!(
                diagnostics,
                "Unfinished provider output · turn {} · attempt {} · {} retained item(s)",
                terminal_text(turn_id.as_str()),
                terminal_text(attempt_id.as_str()),
                items.len()
            )?;
            if *omitted_items > 0 {
                writeln!(
                    diagnostics,
                    "  {omitted_items} items omitted ({omitted_bytes} bytes)"
                )?;
            }
            writeln!(
                diagnostics,
                "  Use /partial list or /partial show ATTEMPT ITEM [OFFSET]."
            )?;
        }
        ProductViewContent::Tool(tool) => {
            let operation = crate::tool_output::operation_label(tool);
            let subject = crate::tool_output::tool_subject(tool);
            let state = human_tool_status(tool, active_turn_id);
            if subject.is_empty() {
                writeln!(diagnostics, "[{}] {}", state, terminal_text(operation))?;
            } else {
                writeln!(
                    diagnostics,
                    "[{}] {} · {}",
                    state,
                    terminal_text(operation),
                    terminal_text(&subject)
                )?;
            }
            if let Some(plan) = task_plan_for_item(item, plan) {
                render_task_plan(diagnostics, plan, previous_plan)?;
            }
            render_verification(diagnostics, tool, show_tool_detail)?;
            if show_tool_detail {
                render_tool_details(diagnostics, tool)?;
            } else {
                if tool.operation == PROCESS_RUN_OPERATION
                    && crate::tool_output::is_process(tool)
                    && tool.state == ToolViewState::Succeeded
                {
                    render_process_exit(diagnostics, tool)?;
                }
                if should_render_tool_preview(tool) {
                    for line in crate::tool_output::preview(tool) {
                        writeln!(diagnostics, "  {}", terminal_text(&line))?;
                    }
                }
            }
        }
        ProductViewContent::ToolRejected {
            operation, message, ..
        } => {
            writeln!(
                diagnostics,
                "{}: not executed — {}",
                terminal_text(operation),
                terminal_text(message)
            )?;
        }
        ProductViewContent::LocalShell(shell) => {
            let scope = match shell.scope {
                codepursuit_protocol::LocalShellScope::Workspace => "workspace",
                codepursuit_protocol::LocalShellScope::Host => "host",
            };
            writeln!(
                diagnostics,
                "[local shell · {scope}] ! {}",
                terminal_text(&flatten_terminal_line(&shell.command))
            )?;
            render_local_shell_result(diagnostics, shell)?;
        }
        ProductViewContent::ContextSummary {
            context_epoch,
            usage,
            elapsed_millis,
            diagnostics: summary_diagnostics,
            ..
        } => {
            writeln!(
                diagnostics,
                "[context] compacted to epoch {}",
                context_epoch.0
            )?;
            if let Some(elapsed_millis) = elapsed_millis {
                writeln!(diagnostics, "  summary elapsed={elapsed_millis}ms")?;
            }
            if let Some(usage) = latest_context_usage(usage) {
                write!(
                    diagnostics,
                    "  summary usage source={} finality={}",
                    usage_source_label(usage.source),
                    usage_finality_label(usage.finality)
                )?;
                if let Some(tokens) = usage.input_tokens {
                    write!(diagnostics, " input_tokens={tokens}")?;
                }
                if let Some(tokens) = usage.output_tokens {
                    write!(diagnostics, " output_tokens={tokens}")?;
                }
                if let Some(tokens) = usage.cache_creation_input_tokens {
                    write!(diagnostics, " cache_creation_input_tokens={tokens}")?;
                }
                if let Some(tokens) = usage.cached_input_tokens {
                    write!(diagnostics, " cached_input_tokens={tokens}")?;
                }
                if let Some(tokens) = usage.reasoning_tokens {
                    write!(diagnostics, " reasoning_tokens={tokens}")?;
                }
                if let Some(tokens) = usage.total_tokens {
                    write!(diagnostics, " total_tokens={tokens}")?;
                }
                writeln!(diagnostics)?;
            }
            for diagnostic in summary_diagnostics {
                writeln!(
                    diagnostics,
                    "  summary diagnostic: {} (disposition={:?})",
                    terminal_text(&diagnostic.human_summary()),
                    diagnostic.disposition
                )?;
            }
        }
        ProductViewContent::Review(review) => render_review_item(diagnostics, review)?,
    }
    diagnostics.flush()
}

fn render_local_shell_result(
    diagnostics: &mut dyn Write,
    shell: &crate::view::LocalShellView,
) -> io::Result<()> {
    for line in crate::tool_output::local_shell_preview(shell.outcome, shell.result.as_ref()) {
        if line.starts_with("sandbox:")
            || line.starts_with("filesystem:")
            || line.starts_with("network:")
        {
            continue;
        }
        writeln!(
            diagnostics,
            "  {}",
            terminal_text(&flatten_terminal_line(&line))
        )?;
    }
    diagnostics.flush()
}

fn flatten_terminal_line(text: &str) -> String {
    text.replace('\n', "\\n").replace('\t', "\\t")
}

fn process_output_delta(previous: &str, current: &str) -> String {
    if let Some(suffix) = current.strip_prefix(previous) {
        return suffix.to_owned();
    }
    let previous_bytes = previous.as_bytes();
    let current_bytes = current.as_bytes();
    let overlap = (0..=previous_bytes.len().min(current_bytes.len()))
        .rev()
        .find(|length| {
            previous.is_char_boundary(previous.len() - length)
                && current.is_char_boundary(*length)
                && previous_bytes[previous.len() - length..] == current_bytes[..*length]
        })
        .unwrap_or(0);
    current[overlap..].to_owned()
}

fn render_task_plan(
    diagnostics: &mut dyn Write,
    plan: &crate::TaskPlanView,
    previous_plan: Option<&crate::TaskPlanView>,
) -> io::Result<()> {
    if let Some(previous) = previous_plan.filter(|previous| plan_has_same_content(previous, plan)) {
        for (previous_step, step) in previous.steps.iter().zip(&plan.steps) {
            if previous_step.status != step.status {
                writeln!(
                    diagnostics,
                    "  [{}] {}",
                    plan_status_label(step.status),
                    terminal_text(&step.description)
                )?;
            }
        }
        return Ok(());
    }

    if let Some(explanation) = plan.explanation.as_ref() {
        writeln!(diagnostics, "  {}", terminal_text(explanation))?;
    }
    for step in &plan.steps {
        writeln!(
            diagnostics,
            "  [{}] {}",
            plan_status_label(step.status),
            terminal_text(&step.description)
        )?;
    }
    Ok(())
}

fn render_background_task_terminal(
    diagnostics: &mut dyn Write,
    task: &codepursuit_storage::BackgroundProcessTask,
    terminal_mode: Option<bool>,
) -> io::Result<()> {
    let value = task
        .terminal_json
        .as_deref()
        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok());
    let combined_terminal = terminal_mode == Some(true)
        || value
            .as_ref()
            .and_then(|value| value.get("output_mode"))
            .and_then(serde_json::Value::as_str)
            == Some("combined_terminal");
    if combined_terminal {
        writeln!(
            diagnostics,
            "  output mode: combined terminal stream (stdout + stderr)"
        )?;
        writeln!(diagnostics, "  stderr: merged into stdout")?;
    }
    let Some(value) = value else {
        return Ok(());
    };
    if let Some(exit_code) = value.get("exit_code").and_then(serde_json::Value::as_i64) {
        writeln!(diagnostics, "  exit: {exit_code}")?;
    }
    let streams: &[&str] = if combined_terminal {
        &["stdout"]
    } else {
        &["stdout", "stderr"]
    };
    for stream in streams {
        let retained = value
            .get(format!("{stream}_retained_bytes"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let omitted = value
            .get(format!("{stream}_omitted_bytes"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let unavailable = value
            .get("output_unavailable")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|values| values.iter().any(|item| item.as_str() == Some(*stream)));
        if unavailable {
            writeln!(diagnostics, "  {stream}: retained output unavailable")?;
        } else if retained > 0 || omitted > 0 {
            writeln!(
                diagnostics,
                "  {stream}: {retained} retained bytes, {omitted} omitted bytes"
            )?;
        }
    }
    Ok(())
}

fn should_render_tool_preview(tool: &ToolView) -> bool {
    tool.state != ToolViewState::Succeeded
        || !crate::tool_output::is_process(tool)
        || crate::tool_output::is_background_verification(tool)
}

fn render_process_exit(diagnostics: &mut dyn Write, tool: &ToolView) -> io::Result<()> {
    let result = verification_result(tool).expect("successful process tool has a result");
    if result.sensitivity() == ToolResultSensitivity::Sensitive {
        return Ok(());
    }
    let codepursuit_protocol::ToolResultContent::Json(json) = result.content() else {
        panic!("successful process result is canonical JSON");
    };
    let value: serde_json::Value =
        serde_json::from_str(json).expect("canonical process result remains valid JSON");
    if let Some(launch) = crate::tool_output::background_launch(tool, &value) {
        writeln!(
            diagnostics,
            "  {}",
            terminal_text(launch.heading().as_deref().unwrap_or(json))
        )?;
        if value.get("output_mode").and_then(serde_json::Value::as_str) == Some("combined_terminal")
        {
            writeln!(
                diagnostics,
                "  output mode: combined terminal stream (stdout + stderr)"
            )?;
        }
        return Ok(());
    }
    let exit = value
        .get("exit_code")
        .and_then(serde_json::Value::as_i64)
        .expect("successful foreground process result has exit_code");
    writeln!(diagnostics, "  exit {exit}")?;
    for stream in ["stdout", "stderr"] {
        if let Some(gap) = crate::tool_output::capture_gap(&value, stream) {
            writeln!(diagnostics, "  {}", terminal_text(&gap))?;
        }
    }
    Ok(())
}

fn output_stream_offset(
    stream: &str,
    mut words: std::str::SplitWhitespace<'_>,
) -> Option<(ToolOutputStream, u64)> {
    let stream = match stream {
        "stdout" => ToolOutputStream::Stdout,
        "stderr" => ToolOutputStream::Stderr,
        _ => return None,
    };
    let offset = words
        .next()
        .map(str::parse::<u64>)
        .transpose()
        .ok()?
        .unwrap_or(0);
    if words.next().is_some() {
        return None;
    }
    Some((stream, offset))
}

fn tool_detail_request(argument: &str) -> Option<(usize, Option<(ToolOutputStream, u64)>)> {
    let mut words = argument.split_whitespace();
    let index = words
        .next()?
        .parse::<usize>()
        .ok()
        .filter(|index| *index > 0)?;
    let page = match words.next() {
        None => None,
        Some(stream) => Some(output_stream_offset(stream, words)?),
    };
    Some((index, page))
}

fn render_task_output(
    runtime: &SessionRuntime,
    diagnostics: &mut dyn Write,
    mut words: std::str::SplitWhitespace<'_>,
) -> io::Result<()> {
    let id = words.next();
    let page = match words.next() {
        None => Some((ToolOutputStream::Stdout, 0)),
        Some(stream) => output_stream_offset(stream, words),
    };
    let (Some(id), Some((mut stream, offset))) = (id, page) else {
        return writeln!(
            diagnostics,
            "Usage: /tasks output TASK_ID [stdout|stderr [OFFSET]]"
        );
    };
    if runtime.background_process_terminal_mode(id) == Some(true) {
        writeln!(diagnostics, "Combined terminal output (stdout + stderr)")?;
        stream = ToolOutputStream::Stdout;
    }
    let page = match runtime.read_background_process_output(
        id,
        stream,
        offset,
        crate::DEFAULT_PROCESS_OUTPUT_READ_BYTES,
    ) {
        Ok(page) => page,
        Err(error) => {
            return writeln!(
                diagnostics,
                "Output unavailable: {}",
                terminal_text(&error.to_string())
            );
        }
    };
    let page = crate::tools::output_text::background(page).map_err(io::Error::other)?;
    render_task_output_page(diagnostics, &page, stream, id)
}

fn render_task_output_page(
    diagnostics: &mut dyn Write,
    page: &codepursuit_storage::ToolOutputPage,
    stream: ToolOutputStream,
    task_id: &str,
) -> io::Result<()> {
    // Background cursors address the original stream, including omitted bytes.
    let end = page.offset + page.bytes.len() as u64;
    let total = page.stored_bytes + page.unavailable_bytes;
    writeln!(
        diagnostics,
        "{} · bytes {}..{end} of {total} total",
        stream.as_str(),
        page.offset
    )?;
    if page.unavailable_bytes > 0 {
        writeln!(
            diagnostics,
            "{} bytes retained · bytes {}..{} unavailable",
            page.stored_bytes,
            page.head_bytes,
            page.head_bytes + page.unavailable_bytes
        )?;
    }
    writeln!(
        diagnostics,
        "{}",
        terminal_text(&String::from_utf8_lossy(&page.bytes))
    )?;
    if let Some(next) = page.next_offset {
        writeln!(
            diagnostics,
            "Next: /tasks output {} {} {next}",
            terminal_text(task_id),
            stream.as_str()
        )?;
    }
    Ok(())
}

fn render_retained_tool_output(
    runtime: &SessionRuntime,
    diagnostics: &mut dyn Write,
    tool: &ToolView,
    index: usize,
    stream: ToolOutputStream,
    offset: u64,
) -> io::Result<()> {
    let Some(CanonicalToolOutcome::Effect(effect)) = &tool.outcome else {
        return writeln!(diagnostics, "This Tool has no retained output.");
    };
    let Some(result) = &effect.result else {
        return writeln!(diagnostics, "This Tool has no retained output.");
    };
    if result.sensitivity() == ToolResultSensitivity::Sensitive {
        return writeln!(diagnostics, "Sensitive output withheld.");
    }
    if !result
        .output_references()
        .iter()
        .any(|reference| reference.stream == stream)
    {
        return writeln!(
            diagnostics,
            "No retained {}; use /tools {index} for the summary.",
            stream.as_str()
        );
    }
    let page = match runtime.read_tool_output(
        &tool.attempt_id,
        &effect.effect_id,
        stream,
        offset,
        codepursuit_storage::DEFAULT_TOOL_OUTPUT_PAGE_BYTES,
    ) {
        Ok(page) => page,
        Err(error) => {
            return writeln!(
                diagnostics,
                "Output unavailable: {}",
                terminal_text(&error.to_string())
            );
        }
    };
    let page = crate::tools::output_text::retained(page).map_err(io::Error::other)?;
    let end = page.offset + page.bytes.len() as u64;
    writeln!(
        diagnostics,
        "{} · retained bytes {}..{end} of {}",
        stream.as_str(),
        page.offset,
        page.stored_bytes
    )?;
    if let codepursuit_protocol::ToolResultContent::Json(json) = result.content()
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(json)
        && let Some(gap) = crate::tool_output::capture_gap(&value, stream.as_str())
    {
        writeln!(diagnostics, "{}", terminal_text(&gap))?;
    }
    if page.unavailable_bytes > 0 {
        writeln!(
            diagnostics,
            "Original bytes {}..{} unavailable · retained tail starts at offset {}.",
            page.head_bytes,
            page.head_bytes + page.unavailable_bytes,
            page.head_bytes
        )?;
    }
    writeln!(
        diagnostics,
        "{}",
        terminal_text(&String::from_utf8_lossy(&page.bytes))
    )?;
    if let Some(next) = page.next_offset {
        writeln!(
            diagnostics,
            "Next: /tools {index} {} {next}",
            stream.as_str()
        )?;
    }
    Ok(())
}

fn render_tool_details(diagnostics: &mut dyn Write, tool: &ToolView) -> io::Result<()> {
    if let Some(rule_id) = tool
        .approval
        .as_ref()
        .and_then(|approval| approval.permission_rule_id.as_deref())
    {
        writeln!(
            diagnostics,
            "  allowed by exact-call permission rule {}",
            terminal_text(rule_id)
        )?;
    }
    if let Some(note) = tool
        .approval
        .as_ref()
        .and_then(|approval| approval.rejection_note.as_deref())
    {
        writeln!(diagnostics, "  rejection note:")?;
        for line in terminal_text(note).lines() {
            writeln!(diagnostics, "    {line}")?;
        }
    }
    let Some(outcome) = tool.outcome.as_ref() else {
        writeln!(diagnostics, "  outcome: not settled")?;
        return Ok(());
    };
    match outcome {
        CanonicalToolOutcome::Effect(effect) => {
            render_tool_result_details(diagnostics, tool, effect.result.as_ref())?;
        }
        CanonicalToolOutcome::Effects(effects) => {
            for effect in effects.effects() {
                match effect {
                    codepursuit_protocol::EffectDisposition::Observed(effect) => {
                        writeln!(
                            diagnostics,
                            "  effect {}:",
                            terminal_text(effect.effect_id.as_str())
                        )?;
                        render_tool_result_details(diagnostics, tool, effect.result.as_ref())?;
                    }
                    codepursuit_protocol::EffectDisposition::NotExecuted(effect) => {
                        let reason = match effect.reason {
                            codepursuit_protocol::EffectNotExecutedReason::InterruptedBeforeStart => {
                                "interrupted before start"
                            }
                            codepursuit_protocol::EffectNotExecutedReason::PriorEffectDidNotApply => {
                                "prior effect did not apply"
                            }
                        };
                        writeln!(
                            diagnostics,
                            "  effect {}: not executed · {reason}",
                            terminal_text(effect.effect_id.as_str())
                        )?;
                    }
                }
            }
        }
        CanonicalToolOutcome::NotExecuted(outcome) => {
            let reason = match &outcome.reason {
                codepursuit_protocol::ToolNotExecutedReason::AuthorizationDenied => {
                    "authorization denied"
                }
                codepursuit_protocol::ToolNotExecutedReason::ApprovalDenied => "approval denied",
                codepursuit_protocol::ToolNotExecutedReason::InterruptedBeforeStart => {
                    "interrupted before start"
                }
                codepursuit_protocol::ToolNotExecutedReason::ProposalRejected { message } => {
                    message.as_str()
                }
            };
            writeln!(diagnostics, "  outcome: {}", terminal_text(reason))?;
        }
    }
    Ok(())
}

fn render_tool_result_details(
    diagnostics: &mut dyn Write,
    tool: &ToolView,
    result: Option<&codepursuit_protocol::ToolResult>,
) -> io::Result<()> {
    let Some(result) = result else {
        writeln!(diagnostics, "  captured output: not available")?;
        return Ok(());
    };
    if result.sensitivity() == ToolResultSensitivity::Sensitive {
        writeln!(diagnostics, "  captured output: Sensitive output withheld")?;
        return Ok(());
    }
    writeln!(diagnostics, "  captured output:")?;
    match result.content() {
        codepursuit_protocol::ToolResultContent::Text(text) => {
            if text.is_empty() {
                writeln!(diagnostics, "    result: (empty)")?;
            } else {
                for line in text.lines() {
                    writeln!(diagnostics, "    result: {}", terminal_text(line))?;
                }
            }
        }
        codepursuit_protocol::ToolResultContent::Json(json)
            if crate::tool_output::is_process(tool) || crate::tool_output::is_hook(tool) =>
        {
            let value: serde_json::Value =
                serde_json::from_str(json).expect("canonical process result remains valid JSON");
            if let Some(launch) = crate::tool_output::background_launch(tool, &value) {
                let Some(heading) = launch.heading() else {
                    return writeln!(diagnostics, "    result: {}", terminal_text(json));
                };
                writeln!(diagnostics, "    {}", terminal_text(&heading))?;
                if let Some(error) = launch.error {
                    writeln!(diagnostics, "    error: {}", terminal_text(error))?;
                }
                if let Some(detail) = launch.detail {
                    writeln!(diagnostics, "    detail: {}", terminal_text(detail))?;
                }
                return Ok(());
            }
            let object = value
                .as_object()
                .expect("canonical process result is a JSON object");
            for stream in ["stdout", "stderr"] {
                let omitted = value[format!("{stream}_omitted_bytes")]
                    .as_u64()
                    .expect("process omission counts are unsigned integers");
                if omitted > 0 {
                    let availability = if result
                        .output_references()
                        .iter()
                        .any(|reference| reference.stream.as_str() == stream)
                    {
                        "not shown; retained output available"
                    } else {
                        "not captured"
                    };
                    writeln!(
                        diagnostics,
                        "    {stream}: … {omitted} bytes {availability}"
                    )?;
                }
                let text = object[stream]
                    .as_str()
                    .expect("process output streams are text");
                if text.is_empty() {
                    writeln!(diagnostics, "    {stream}: (empty)")?;
                } else {
                    for line in text.lines() {
                        writeln!(diagnostics, "    {stream}: {}", terminal_text(line))?;
                    }
                }
            }
            for (key, value) in object {
                if !matches!(key.as_str(), "stdout" | "stderr") {
                    writeln!(
                        diagnostics,
                        "    {}: {}",
                        terminal_text(key),
                        terminal_text(&value.to_string())
                    )?;
                }
            }
        }
        codepursuit_protocol::ToolResultContent::Json(json) => {
            let value: serde_json::Value =
                serde_json::from_str(json).expect("canonical Tool JSON remains valid");
            let pretty = serde_json::to_string_pretty(&value)
                .expect("canonical Tool JSON remains serializable");
            for line in pretty.lines() {
                writeln!(diagnostics, "    result: {}", terminal_text(line))?;
            }
        }
    }
    Ok(())
}

fn render_committed_final_assistant(output: &mut dyn Write, text: &str) -> io::Result<()> {
    writeln!(output, "{}", terminal_text(text))?;
    output.flush()
}

fn active_turn_for_view(view: &ProductView) -> Option<&TurnId> {
    let turn = view.runtime.turn.as_ref()?;
    matches!(
        turn.state,
        SnapshotTurnState::Active | SnapshotTurnState::Interrupting | SnapshotTurnState::Committing
    )
    .then_some(&turn.turn_id)
}

fn human_tool_status(tool: &ToolView, active_turn_id: Option<&TurnId>) -> &'static str {
    if crate::tool_output::edit_needs_rule_review(tool) {
        return "not executed";
    }
    human_tool_state_label(
        tool.state,
        tool.outcome.is_some(),
        &tool.turn_id,
        active_turn_id,
    )
}

fn human_tool_state_label(
    state: ToolViewState,
    has_outcome: bool,
    tool_turn_id: &TurnId,
    active_turn_id: Option<&TurnId>,
) -> &'static str {
    if !has_outcome && active_turn_id != Some(tool_turn_id) {
        return match state {
            ToolViewState::Pending | ToolViewState::ApprovalPending => "not executed",
            ToolViewState::Prepared | ToolViewState::UserInputPending | ToolViewState::Running => {
                "not completed"
            }
            _ => tool_state_label(state),
        };
    }
    tool_state_label(state)
}

fn render_verification(
    diagnostics: &mut dyn Write,
    tool: &ToolView,
    show_tool_detail: bool,
) -> io::Result<()> {
    if tool.operation != VERIFICATION_RUN_OPERATION
        || tool.principal_kind != ToolPrincipalKindView::Builtin
        || tool.principal_id != BUILTIN_TOOL_PRINCIPAL_ID_V1
        || tool.outcome.is_none()
        || crate::tool_output::is_background_verification(tool)
    {
        return Ok(());
    }

    let Some(result) = verification_result(tool) else {
        writeln!(diagnostics, "  verification conclusion: none")?;
        return Ok(());
    };
    if result.sensitivity() == ToolResultSensitivity::Sensitive {
        return Ok(());
    }
    let summary = crate::tool_output::verification_summary(tool)
        .expect("a non-sensitive verification result has a human summary");
    if summary.conclusion == "passed" {
        writeln!(diagnostics, "  verification conclusion: passed")?;
    } else if let Some(exit_code) = summary.exit_code {
        writeln!(
            diagnostics,
            "  verification conclusion: {} (exit {})",
            terminal_text(&summary.conclusion),
            exit_code
        )?;
    } else {
        writeln!(
            diagnostics,
            "  verification conclusion: {}",
            terminal_text(&summary.conclusion)
        )?;
    }
    if !show_tool_detail && tool.state == ToolViewState::Succeeded {
        let value: serde_json::Value = serde_json::from_str(result.content().as_str())
            .expect("canonical verification result remains valid JSON");
        for stream in ["stdout", "stderr"] {
            if let Some(gap) = crate::tool_output::capture_gap(&value, stream) {
                writeln!(diagnostics, "  {}", terminal_text(&gap))?;
            }
        }
    }
    Ok(())
}

fn verification_result(tool: &ToolView) -> Option<&codepursuit_protocol::ToolResult> {
    let CanonicalToolOutcome::Effect(effect) = tool.outcome.as_ref()? else {
        return None;
    };
    effect.result.as_ref()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileCheckRequest {
    Latest,
    Exact(ModelAttemptId, EffectId),
    List,
    Result,
}

pub(crate) fn compare_file_check_from_roots(
    check: &RecordedVerification,
    database_path: &std::path::Path,
    session_id: &SessionId,
    roots: &[Arc<codepursuit_platform::ManagedWorkspace>],
    cancellation: &ProcessCancellation,
) -> Result<crate::VerificationFileComparison, String> {
    if cancellation.is_cancelled() {
        return Err("File comparison cancelled".to_owned());
    }
    if check.file_baseline.is_none() {
        return Ok(crate::VerificationFileComparison::NoBaseline);
    }
    let journal = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
        database_path,
        session_id.clone(),
    )
    .map_err(|error| error.to_string())?;
    crate::compare_verification_files(
        check,
        &journal,
        |workspace_id| {
            roots
                .iter()
                .find(|root| root.binding().workspace_id() == workspace_id)
                .cloned()
                .ok_or_else(|| {
                    format!(
                        "Workspace ID {} is not configured for this Session",
                        workspace_id.as_str()
                    )
                })
        },
        || cancellation.is_cancelled(),
    )
}

pub(crate) fn file_check_command(input: &str) -> Option<Result<FileCheckRequest, String>> {
    let (command, rest) = input.trim_start().split_once(char::is_whitespace)?;
    if command != "/changes" {
        return None;
    }
    let rest = rest.trim_start();
    let (option, arguments) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    if option != "--check-files" {
        return None;
    }
    let Some(arguments) = split_file_check_arguments(arguments.trim_start()) else {
        return Some(Err(
            "/changes --check-files has an unclosed quote or trailing escape".to_owned(),
        ));
    };
    let arguments = arguments.iter().map(String::as_str).collect::<Vec<_>>();
    let request = match arguments.as_slice() {
        [] => Ok(FileCheckRequest::Latest),
        ["--list"] => Ok(FileCheckRequest::List),
        ["--result"] => Ok(FileCheckRequest::Result),
        [attempt, effect] if !attempt.starts_with('-') && !effect.starts_with('-') => {
            ModelAttemptId::new(*attempt)
                .and_then(|attempt| EffectId::new(*effect).map(|effect| (attempt, effect)))
                .map(|(attempt, effect)| FileCheckRequest::Exact(attempt, effect))
                .map_err(|_| "Invalid attempt or effect ID".to_owned())
        }
        _ => Err(
            "Usage: /changes --check-files [ATTEMPT_ID EFFECT_ID | --list | --result]".to_owned(),
        ),
    };
    Some(request)
}

fn split_file_check_arguments(arguments: &str) -> Option<Vec<String>> {
    let mut normalized = String::with_capacity(arguments.len());
    let mut single_quoted = false;
    let mut double_quoted = false;
    let mut escaped = false;
    let mut comment = false;
    let mut word_start = true;
    for character in arguments.chars() {
        if comment {
            normalized.push(character);
            if character == '\n' {
                comment = false;
                word_start = true;
            }
            continue;
        }
        if escaped {
            normalized.push(character);
            escaped = false;
            continue;
        }
        if single_quoted {
            single_quoted = character != '\'';
        } else if double_quoted {
            match character {
                '"' => double_quoted = false,
                '\\' => escaped = true,
                _ => {}
            }
        } else {
            match character {
                '\'' => {
                    single_quoted = true;
                    word_start = false;
                }
                '"' => {
                    double_quoted = true;
                    word_start = false;
                }
                '\\' => {
                    escaped = true;
                    word_start = false;
                }
                '#' if word_start => comment = true,
                character if character.is_whitespace() => {
                    word_start = true;
                    if !matches!(character, ' ' | '\t' | '\n') {
                        normalized.push(' ');
                        continue;
                    }
                }
                _ => word_start = false,
            }
        }
        normalized.push(character);
    }
    shlex::split(&normalized)
}

fn parse_changes_command(
    input: &str,
) -> Result<(ChangeScope, Option<String>, bool, Option<WorkspaceId>), String> {
    let rest = input
        .strip_prefix("/changes")
        .expect("parse_changes_command is called for /changes input")
        .trim();
    if rest.is_empty() {
        return Ok((ChangeScope::Worktree, None, false, None));
    }
    let mut scope = ChangeScope::Worktree;
    let mut scope_selected = false;
    let mut path = None;
    let mut history = false;
    let mut workspace_id = None;
    let mut arguments = rest;
    while !arguments.is_empty() {
        let (argument, remaining) = arguments
            .split_once(char::is_whitespace)
            .unwrap_or((arguments, ""));
        arguments = remaining.trim_start();
        match argument {
            "--history" => {
                if history {
                    return Err("/changes accepts --history once".to_owned());
                }
                history = true;
            }
            "--workspace" => {
                if workspace_id.is_some() {
                    return Err("/changes accepts --workspace once".to_owned());
                }
                let (value, remaining) = arguments
                    .split_once(char::is_whitespace)
                    .unwrap_or((arguments, ""));
                if value.is_empty() {
                    return Err("/changes --workspace requires one Workspace ID".to_owned());
                }
                arguments = remaining.trim_start();
                workspace_id =
                    Some(WorkspaceId::new(value.to_owned()).map_err(|_| {
                        "/changes --workspace requires one Workspace ID".to_owned()
                    })?);
            }
            "--staged" => {
                if scope_selected {
                    return Err("/changes accepts only one of --staged or --base".to_owned());
                }
                scope = ChangeScope::Staged;
                scope_selected = true;
            }
            "--base" => {
                if scope_selected {
                    return Err("/changes accepts only one of --staged or --base".to_owned());
                }
                let (base, remaining) = arguments
                    .split_once(char::is_whitespace)
                    .unwrap_or((arguments, ""));
                if base.is_empty() {
                    return Err("/changes --base requires one ref".to_owned());
                }
                arguments = remaining.trim_start();
                scope = ChangeScope::Base(base.to_owned());
                scope_selected = true;
            }
            "--path" => {
                if arguments.is_empty() {
                    return Err("/changes --path requires one Workspace-relative path".to_owned());
                }
                path = Some(arguments.to_owned());
                break;
            }
            _ => return Err(format!("unknown /changes option {argument}")),
        }
    }
    if history && path.is_none() {
        return Err("/changes --history requires --path <workspace-file>".to_owned());
    }
    if history && scope_selected {
        return Err("/changes --history cannot be combined with --base or --staged".to_owned());
    }
    Ok((scope, path, history, workspace_id))
}

fn load_changes(
    workspace: &codepursuit_platform::ManagedWorkspace,
    scope: &ChangeScope,
    path: Option<&str>,
    cancellation: &ProcessCancellation,
) -> io::Result<(ChangeListing, Option<ChangePatch>)> {
    let listing = list_workspace_changes(workspace, scope, cancellation)?;
    let patch = match path {
        Some(path) => {
            let file = listing
                .files
                .iter()
                .find(|file| file.path.as_str() == path)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("path is not present in the selected change scope: {path}"),
                    )
                })?;
            Some(read_workspace_change(
                workspace,
                &listing,
                file,
                cancellation,
            )?)
        }
        None => None,
    };
    Ok((listing, patch))
}

pub fn write_changes(
    diagnostics: &mut dyn Write,
    session_id: &str,
    listing: &ChangeListing,
    verifications: &[RecordedVerification],
    path: Option<&str>,
    patch: Option<&ChangePatch>,
) -> io::Result<()> {
    writeln!(diagnostics, "Session: {}", terminal_text(session_id))?;
    writeln!(
        diagnostics,
        "Workspace ID: {}",
        terminal_text(listing.workspace_id.as_str())
    )?;
    writeln!(diagnostics, "Scope: {}", change_scope_label(&listing.scope))?;
    if let Some(base) = listing.base_commit.as_deref() {
        writeln!(diagnostics, "Base commit: {}", terminal_text(base))?;
    }
    writeln!(diagnostics, "Files: {}", listing.files.len())?;
    for file in &listing.files {
        writeln!(
            diagnostics,
            "  {}\t{}",
            terminal_text(&file.status),
            terminal_text(&file.path)
        )?;
    }
    writeln!(diagnostics, "Verification history:")?;
    crate::changes::write_verification_history_rows(diagnostics, verifications)?;
    if verifications
        .iter()
        .any(|check| check.file_baseline.is_some())
    {
        writeln!(
            diagnostics,
            "  File baselines: /changes --check-files --list (or codepursuit changes --config <path> --check-files --list)."
        )?;
    }
    writeln!(
        diagnostics,
        "  Recorded results; rerun checks after editing files."
    )?;
    if let Some(path) = path {
        writeln!(diagnostics, "Path: {}", terminal_text(path))?;
        writeln!(diagnostics, "Patch:")?;
        if let Some(patch) = patch {
            write!(diagnostics, "{}", terminal_text(&patch.text))?;
            if !patch.text.ends_with('\n') {
                writeln!(diagnostics)?;
            }
            writeln!(diagnostics, "Omitted bytes: {}", patch.omitted_bytes)?;
        } else {
            writeln!(diagnostics, "none")?;
        }
    }
    Ok(())
}

fn change_scope_label(scope: &ChangeScope) -> String {
    match scope {
        ChangeScope::Worktree => "worktree (unstaged + untracked)".to_owned(),
        ChangeScope::Staged => "staged".to_owned(),
        ChangeScope::Base(base) => format!("base {}", terminal_text(base)),
        ChangeScope::Commit(commit) => format!("commit {}", terminal_text(commit)),
        ChangeScope::Branch {
            head,
            base,
            comparison,
        } => format!(
            "branch {} · {} base {}",
            terminal_text(head),
            match comparison {
                codepursuit_protocol::ReviewComparisonMode::Exact => "exact",
                codepursuit_protocol::ReviewComparisonMode::MergeBase => "merge-base",
            },
            terminal_text(base),
        ),
    }
}

pub(crate) fn coding_recovery_hint(
    task: &codepursuit_storage::BackgroundCodingTask,
) -> Option<String> {
    if task.state != codepursuit_storage::BackgroundCodingTaskState::OutcomeUnknown {
        return None;
    }
    Some(if task.parent_acknowledged_at_milliseconds.is_some() {
        "User acknowledged the unknown outcome. The workspace stays isolated.".to_owned()
    } else {
        format!(
            "Check files and history, then /tasks acknowledge {} to set this task aside.",
            terminal_text(&task.spec.task_id)
        )
    })
}

pub(crate) fn coding_task_action(
    runtime: &mut SessionRuntime,
    arguments: &str,
) -> io::Result<String> {
    let mut words = arguments.split_whitespace();
    match words.next() {
        Some("release") => return release_task(runtime, arguments),
        Some("acknowledge") => {}
        _ => return Ok("Usage: /tasks acknowledge TASK_ID".to_owned()),
    }
    let (Some(task_id), None) = (words.next(), words.next()) else {
        return Ok("Usage: /tasks acknowledge TASK_ID".to_owned());
    };
    match runtime.acknowledge_background_coding_task(task_id) {
        Ok(()) => Ok(format!(
            "{} acknowledged. Outcome still unknown. Workspace kept isolated.",
            terminal_text(task_id)
        )),
        Err(crate::session::SessionRuntimeError::Storage(
            codepursuit_storage::SqliteJournalError::BackgroundCodingTaskConflict {
                detail, ..
            },
        )) => Ok(terminal_text(&detail).into_owned()),
        Err(crate::session::SessionRuntimeError::Storage(
            codepursuit_storage::SqliteJournalError::BackgroundCodingTaskNotFound { .. },
        )) => Ok(format!("Unknown coding task: {}", terminal_text(task_id))),
        Err(error) => Err(io::Error::other(error.to_string())),
    }
}

pub(crate) fn release_task(runtime: &mut SessionRuntime, arguments: &str) -> io::Result<String> {
    let mut words = arguments.split_whitespace().skip(1);
    let (task_id, result) = match (words.next(), words.next(), words.next(), words.next()) {
        (Some(task_id), None, _, _) => (task_id, runtime.release_background_coding_task(task_id)),
        (Some(task_id), Some("--discard"), Some(token), None) => (
            task_id,
            runtime.release_background_coding_task_with_discard(task_id, Some(token)),
        ),
        _ => return Ok("Usage: /tasks release TASK_ID [--discard TOKEN]".to_owned()),
    };
    match result {
        Ok(true) => Ok(format!("{}  workspace released", terminal_text(task_id))),
        Ok(false) => Ok(format!(
            "{}  workspace already released",
            terminal_text(task_id)
        )),
        Err(
            error @ crate::session::SessionRuntimeError::Storage(
                codepursuit_storage::SqliteJournalError::BackgroundCodingTaskCommitOutcomeUnknown {
                    ..
                },
            ),
        ) => Err(io::Error::other(error.to_string())),
        Err(crate::session::SessionRuntimeError::Storage(
            codepursuit_storage::SqliteJournalError::BackgroundCodingTaskConflict {
                detail, ..
            },
        )) => Ok(terminal_text(&detail).into_owned()),
        Err(error) => Ok(format!(
            "Release failed: {}",
            terminal_text(&error.to_string())
        )),
    }
}

fn command_action(runtime: &SessionRuntime, command: RuntimeCommand) -> OwnerAction<()> {
    OwnerAction::Command {
        command,
        cursor: runtime.cursor(),
        metadata: (),
    }
}

fn command_id(runtime: &SessionRuntime, kind: &str) -> CommandId {
    CommandId::new(format!(
        "{}:cli:{}:{kind}",
        runtime.projection().session_id().as_str(),
        runtime.projection().revision().0
    ))
    .expect("Session, revision, and command kind form a non-empty Command ID")
}

fn input_preview(input: &str) -> String {
    let mut characters = input.chars();
    let mut preview = characters
        .by_ref()
        .take(80)
        .map(|character| {
            if character.is_whitespace() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    if characters.next().is_some() {
        preview.push('…');
    }
    if preview.is_empty() {
        "(empty)".to_owned()
    } else {
        preview
    }
}

fn start_turn_id(runtime: &SessionRuntime) -> TurnId {
    let revision = runtime.projection().revision();
    TurnId::new(format!(
        "{}:cli:turn:{}",
        runtime.projection().session_id().as_str(),
        revision.0
    ))
    .expect("Session and revision form a non-empty Turn ID")
}

fn read_input<R: BufRead>(mut input: R, sender: SyncSender<OwnerEvent<CliInput>>) {
    let mut line = Vec::with_capacity(MAX_INTERFACE_JSONL_BYTES);
    loop {
        let event = match read_bounded_line(&mut input, &mut line, MAX_CLI_MATERIAL_BYTES + 1) {
            // CLI EOF closes input, not the owner: already queued follow-ups
            // still run after successful completion of the active Turn.
            Ok(BoundedLine::Eof) => OwnerEvent::Input(CliInput::End),
            Ok(BoundedLine::TooLarge) => OwnerEvent::Input(CliInput::TooLarge),
            Ok(BoundedLine::Line)
                if line.len() - usize::from(line.ends_with(b"\n")) > MAX_CLI_MATERIAL_BYTES =>
            {
                line.clear();
                OwnerEvent::Input(CliInput::TooLarge)
            }
            Ok(BoundedLine::Line) => OwnerEvent::Input(CliInput::Line(std::mem::take(&mut line))),
            Err(error) => OwnerEvent::InputError(error),
        };
        let finished = matches!(
            event,
            OwnerEvent::Input(CliInput::End) | OwnerEvent::InputError(_)
        );
        if sender.send(event).is_err() || finished {
            return;
        }
        if line.capacity() < MAX_INTERFACE_JSONL_BYTES {
            line.reserve(MAX_INTERFACE_JSONL_BYTES - line.capacity());
        }
    }
}

fn tool_state_label(state: ToolViewState) -> &'static str {
    match state {
        ToolViewState::Pending => "pending",
        ToolViewState::Prepared => "prepared",
        ToolViewState::Running => "running",
        ToolViewState::ApprovalPending => "approval",
        ToolViewState::UserInputPending => "question",
        ToolViewState::Succeeded => "ok",
        ToolViewState::Cancelled => "cancelled",
        ToolViewState::TimedOut => "timed_out",
        ToolViewState::Failed => "failed",
        ToolViewState::OutcomeUnknown => "unknown",
        ToolViewState::Denied => "denied",
        ToolViewState::Interrupted => "interrupted",
    }
}

fn render_terminal_tool_summary(diagnostics: &mut dyn Write, view: &ProductView) -> io::Result<()> {
    let Some(turn_id) = view.runtime.turn.as_ref().map(|turn| &turn.turn_id) else {
        return Ok(());
    };
    let tool_count = view
        .items
        .iter()
        .filter_map(|item| tool_for_turn(item, turn_id))
        .count();
    if tool_count == 0 {
        return Ok(());
    }
    if let Some(guidance) = view.unresolved_tool_guidance() {
        writeln!(diagnostics, "  next: {}", terminal_text(&guidance))?;
    }
    writeln!(diagnostics, "  current Turn Tool settlement:")?;
    for tool in view
        .items
        .iter()
        .rev()
        .filter_map(|item| tool_for_turn(item, turn_id))
        .take(MAX_TERMINAL_TOOL_SUMMARY)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        writeln!(
            diagnostics,
            "    tool={} operation={} state={}",
            terminal_text(tool.tool_call_id.as_str()),
            terminal_text(&tool.operation),
            terminal_tool_state_label(tool.state),
        )?;
        if tool.principal_kind == ToolPrincipalKindView::Mcp
            && tool.state == ToolViewState::OutcomeUnknown
            && tool
                .effects
                .iter()
                .any(|effect| effect.recovery == EffectRecoveryView::ManualRecovery)
        {
            render_tool_details(diagnostics, tool)?;
        }
    }
    if tool_count > MAX_TERMINAL_TOOL_SUMMARY {
        writeln!(
            diagnostics,
            "    {} earlier Tool(s) omitted from this bounded summary",
            tool_count - MAX_TERMINAL_TOOL_SUMMARY
        )?;
    }
    Ok(())
}

fn tool_for_turn<'a>(item: &'a ProductViewItem, turn_id: &TurnId) -> Option<&'a ToolView> {
    let ProductViewContent::Tool(tool) = &item.content else {
        return None;
    };
    (tool.turn_id == *turn_id).then_some(tool)
}

fn terminal_tool_state_label(state: ToolViewState) -> &'static str {
    match state {
        ToolViewState::Succeeded => "completed",
        ToolViewState::OutcomeUnknown => "unknown",
        _ => tool_state_label(state),
    }
}

fn recovery_label(recovery: EffectRecoveryView) -> &'static str {
    match recovery {
        EffectRecoveryView::SafeRetry => "safe_retry",
        EffectRecoveryView::RetryWithIdempotencyKey => "idempotency_key",
        EffectRecoveryView::ReconcileBeforeRetry => "reconcile_before_retry",
        EffectRecoveryView::ManualRecovery => "manual_recovery",
    }
}

fn plan_status_label(status: TaskPlanStepStatusView) -> &'static str {
    match status {
        TaskPlanStepStatusView::Pending => "pending",
        TaskPlanStepStatusView::InProgress => "in_progress",
        TaskPlanStepStatusView::Completed => "completed",
    }
}

fn turn_state_label(state: SnapshotTurnState) -> &'static str {
    match state {
        SnapshotTurnState::Active => "active",
        SnapshotTurnState::Interrupting => "interrupting",
        SnapshotTurnState::Committing => "committing",
        SnapshotTurnState::Committed => "committed",
        SnapshotTurnState::Interrupted => "interrupted",
        SnapshotTurnState::Failed => "failed",
        SnapshotTurnState::RecoveryRequired => "recovery_required",
    }
}

fn attempt_outcome_label(outcome: ModelAttemptOutcomeView) -> &'static str {
    match outcome {
        ModelAttemptOutcomeView::Completed => "completed",
        ModelAttemptOutcomeView::Incomplete => "incomplete",
        ModelAttemptOutcomeView::Refused => "refused",
        ModelAttemptOutcomeView::Failed => "failed",
        ModelAttemptOutcomeView::Cancelled => "cancelled",
        ModelAttemptOutcomeView::OutcomeUnknown => "outcome_unknown",
    }
}

fn approval_workspace_scope(resources: &[String]) -> String {
    display_list(&visible_approval_resources(resources))
}

fn visible_approval_resources(resources: &[String]) -> Vec<String> {
    resources
        .iter()
        .filter(|resource| {
            !resource.starts_with("mcp-header-map-sha256:")
                && !resource.starts_with("coding-merged:v1:")
        })
        .cloned()
        .collect()
}

fn approval_network_disclosure(
    operation: &str,
    resources: &[String],
    egress_destinations: &[String],
) -> (&'static str, String) {
    if matches!(
        operation,
        PROCESS_RUN_OPERATION | VERIFICATION_RUN_OPERATION
    ) {
        let (_, network_scope) = crate::view::process_scope(resources);
        ("network scope", network_scope.to_owned())
    } else {
        ("egress destinations", display_list(egress_destinations))
    }
}

fn display_list(values: &[String]) -> String {
    if values.is_empty() {
        return "none".to_owned();
    }
    values
        .iter()
        .map(|value| single_line_terminal_text(value))
        .collect::<Vec<_>>()
        .join(", ")
}

fn write_approval_baseline_files(diagnostics: &mut dyn Write, tool: &ToolView) -> io::Result<()> {
    if tool.operation != VERIFICATION_RUN_OPERATION || !crate::tool_output::is_process(tool) {
        return Ok(());
    }
    let arguments: serde_json::Value =
        serde_json::from_str(&tool.arguments).expect("canonical Tool arguments remain valid JSON");
    let Some(files) = arguments
        .get("baseline_files")
        .and_then(serde_json::Value::as_array)
    else {
        return Ok(());
    };
    if files.is_empty() {
        return Ok(());
    }
    writeln!(diagnostics, "  verification file baseline:")?;
    for file in files {
        let workspace_id = file["workspace_id"]
            .as_str()
            .expect("verification baseline has a Workspace ID");
        let path = file["path"]
            .as_str()
            .expect("verification baseline has a path");
        writeln!(
            diagnostics,
            "    {}:{}",
            single_line_terminal_text(workspace_id),
            single_line_terminal_text(path)
        )?;
    }
    Ok(())
}

fn render_service_status_lines(diagnostics: &mut dyn Write, lines: &[String]) -> io::Result<()> {
    for line in lines {
        writeln!(diagnostics, "{}", terminal_text(line))?;
    }
    diagnostics.flush()
}

fn cli_problem(code: &str, message: &str) -> InterfaceProblem {
    InterfaceProblem {
        code: code.to_owned(),
        message: message.to_owned(),
        cause_class: InterfaceCauseClass::MalformedInput,
        remediation: "correct the input and retry".to_owned(),
    }
}

fn approval_required_problem(mode: crate::SessionApproval) -> InterfaceProblem {
    let remediation = match mode {
        crate::SessionApproval::RequireResponse => {
            "Reopen this Session with the Headless controller for its configured external channel."
        }
        crate::SessionApproval::Interactive
        | crate::SessionApproval::Ask
        | crate::SessionApproval::Auto => {
            "Reopen this Session in the interactive CLI or TUI to review the request."
        }
        _ => {
            "The current policy has no approval channel. Inspect the request or interrupt the Turn."
        }
    };
    InterfaceProblem {
        remediation: remediation.to_owned(),
        ..action_required_problem("Approval pending.", InterfaceCauseClass::Authorization)
    }
}

fn action_required_problem(message: &str, cause_class: InterfaceCauseClass) -> InterfaceProblem {
    InterfaceProblem {
        code: "cli.action_required".to_owned(),
        message: message.to_owned(),
        cause_class,
        remediation: if cause_class == InterfaceCauseClass::Recovery {
            RECOVERY_REMEDIATION
        } else {
            "use an appropriate interactive, external, or recovery interface"
        }
        .to_owned(),
    }
}

#[cfg(test)]
mod changes_command_tests {
    use super::*;

    #[test]
    fn file_check_command_selects_latest_exact_and_list() {
        assert_eq!(
            file_check_command("/changes --check-files"),
            Some(Ok(FileCheckRequest::Latest))
        );
        assert_eq!(
            file_check_command("/changes --check-files --list"),
            Some(Ok(FileCheckRequest::List))
        );
        assert_eq!(
            file_check_command("/changes --check-files a e"),
            Some(Ok(FileCheckRequest::Exact(
                ModelAttemptId::new("a").unwrap(),
                EffectId::new("e").unwrap()
            )))
        );
        assert_eq!(
            file_check_command("/changes --check-files attempt1 'builtin-effect:call 1'"),
            Some(Ok(FileCheckRequest::Exact(
                ModelAttemptId::new("attempt1").unwrap(),
                EffectId::new("builtin-effect:call 1").unwrap()
            )))
        );
        assert!(
            file_check_command("/changes --check-files attempt1 'unterminated")
                .unwrap()
                .is_err()
        );
        assert!(
            file_check_command("/changes --check-files a")
                .unwrap()
                .is_err()
        );
        assert!(
            file_check_command("/changes --check-files --list a")
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn file_check_command_handles_unicode_token_boundaries_and_quoted_ids() {
        assert_eq!(
            file_check_command("/changes　--check-files"),
            Some(Ok(FileCheckRequest::Latest))
        );
        assert_eq!(
            file_check_command("/changes\u{00a0}--check-files　--list"),
            Some(Ok(FileCheckRequest::List))
        );
        assert_eq!(
            file_check_command(
                "/changes　--check-files\u{00a0}\"attempt 1\" 'builtin-effect:调用　1'"
            ),
            Some(Ok(FileCheckRequest::Exact(
                ModelAttemptId::new("attempt 1").unwrap(),
                EffectId::new("builtin-effect:调用　1").unwrap(),
            )))
        );
        assert_eq!(file_check_command("/changes　--history"), None);
        assert_eq!(file_check_command("/changes　--check-files-extra"), None);
    }

    #[test]
    fn file_check_command_splits_unquoted_unicode_whitespace_and_preserves_ids() {
        for (input, attempt, effect) in [
            (
                "/changes　--check-files　attempt　builtin-effect:call",
                "attempt",
                "builtin-effect:call",
            ),
            (
                "/changes --check-files attempt\u{00a0}builtin-effect:call",
                "attempt",
                "builtin-effect:call",
            ),
            (
                "/changes　--check-files　'attempt　一'\u{2003}'builtin-effect:文件\u{00a0}1'",
                "attempt　一",
                "builtin-effect:文件\u{00a0}1",
            ),
            (
                "/changes --check-files attempt\\　one　builtin-effect:call\\\u{00a0}one",
                "attempt　one",
                "builtin-effect:call\u{00a0}one",
            ),
            (
                "/changes --check-files \"attempt\\\"　one\"　'builtin-effect:路　1'",
                "attempt\"　one",
                "builtin-effect:路　1",
            ),
            (
                "/changes --check-files attempt # 'ignored　comment\n builtin-effect:call",
                "attempt",
                "builtin-effect:call",
            ),
        ] {
            assert_eq!(
                file_check_command(input),
                Some(Ok(FileCheckRequest::Exact(
                    ModelAttemptId::new(attempt).unwrap(),
                    EffectId::new(effect).unwrap(),
                ))),
                "{input:?}"
            );
        }
    }

    #[test]
    fn file_check_approval_discloses_every_selected_file() {
        let files = (0..8).map(|i| serde_json::json!({"workspace_id": if i % 2 == 0 {"primary"} else {"linked"}, "path": format!("dir/file {i}.rs")})).collect::<Vec<_>>();
        let tool = ToolView {
            turn_id: TurnId::new("turn").unwrap(),
            attempt_id: ModelAttemptId::new("attempt").unwrap(),
            tool_call_id: ToolCallId::new("call").unwrap(),
            intent_digest: "digest".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: VERIFICATION_RUN_OPERATION.to_owned(),
            arguments: serde_json::json!({"baseline_files": files}).to_string(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::ApprovalPending,
            outcome: None,
        };
        let mut output = Vec::new();
        write_approval_baseline_files(&mut output, &tool).unwrap();
        let text = String::from_utf8(output).unwrap();
        for i in 0..8 {
            let root = if i % 2 == 0 { "primary" } else { "linked" };
            assert!(text.contains(&format!("{root}:dir/file {i}.rs")), "{text}");
        }
    }

    #[test]
    fn path_keeps_its_internal_whitespace_and_option_like_text() {
        let (scope, path, history, workspace_id) =
            parse_changes_command("/changes --base HEAD --path notes/with  spaces\t--staged.txt")
                .unwrap();
        assert_eq!(scope, ChangeScope::Base("HEAD".to_owned()));
        assert_eq!(path.as_deref(), Some("notes/with  spaces\t--staged.txt"));
        assert!(!history);
        assert_eq!(workspace_id, None);
    }

    #[test]
    fn managed_history_is_explicit_and_excludes_git_scopes() {
        let (scope, path, history, workspace_id) =
            parse_changes_command("/changes --history --path old/deleted.txt").unwrap();
        assert_eq!(scope, ChangeScope::Worktree);
        assert_eq!(path.as_deref(), Some("old/deleted.txt"));
        assert!(history);
        assert_eq!(workspace_id, None);
        assert!(parse_changes_command("/changes --history").is_err());
        assert!(parse_changes_command("/changes --staged --history --path a.txt").is_err());
        assert!(parse_changes_command("/changes --history --base HEAD --path a.txt").is_err());
    }

    #[test]
    fn changes_text_keeps_verification_roots_and_cwd_distinguishable() {
        let primary = WorkspaceId::new("n22-primary").unwrap();
        let linked = WorkspaceId::new("n22-linked").unwrap();
        let listing = ChangeListing {
            workspace_id: primary.clone(),
            scope: ChangeScope::Worktree,
            base_commit: None,
            head_commit: None,
            base_ref_commit: None,
            files: Vec::new(),
        };
        let verifications = [
            RecordedVerification {
                turn_id: codepursuit_protocol::TurnId::new("primary-turn").unwrap(),
                tool_call_id: ToolCallId::new("primary-call").unwrap(),
                command: "/bin/true".to_owned(),
                conclusion: "passed".to_owned(),
                exit_code: Some(0),
                elapsed_ms: None,
                subsequent_edit: None,
                uncertain_edit: None,
                background: None,
                file_baseline: None,
                workspace_ids: Some(vec![primary.clone(), linked.clone()]),
                cwd_workspace_id: Some(primary),
                cwd: Some(".".to_owned()),
            },
            RecordedVerification {
                turn_id: codepursuit_protocol::TurnId::new("linked-turn").unwrap(),
                tool_call_id: ToolCallId::new("linked-call").unwrap(),
                command: "/bin/true".to_owned(),
                conclusion: "passed".to_owned(),
                exit_code: Some(0),
                elapsed_ms: None,
                subsequent_edit: None,
                uncertain_edit: None,
                background: None,
                file_baseline: None,
                workspace_ids: Some(vec![
                    WorkspaceId::new("n22-primary").unwrap(),
                    linked.clone(),
                ]),
                cwd_workspace_id: Some(linked),
                cwd: Some("work".to_owned()),
            },
            RecordedVerification {
                turn_id: codepursuit_protocol::TurnId::new("old-hook-turn").unwrap(),
                tool_call_id: ToolCallId::new("old-hook-call").unwrap(),
                command: "cargo test".to_owned(),
                conclusion: "passed".to_owned(),
                exit_code: Some(0),
                elapsed_ms: None,
                subsequent_edit: None,
                uncertain_edit: None,
                background: None,
                file_baseline: None,
                workspace_ids: None,
                cwd_workspace_id: None,
                cwd: None,
            },
        ];
        let mut output = Vec::new();
        write_changes(
            &mut output,
            "n22-session",
            &listing,
            &verifications,
            None,
            None,
        )
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert_eq!(
            output
                .matches("visible roots=[n22-primary,n22-linked]")
                .count(),
            2
        );
        assert!(
            output.contains("cwd_workspace_id=n22-primary cwd=."),
            "{output}"
        );
        assert!(
            output.contains("cwd_workspace_id=n22-linked cwd=work"),
            "{output}"
        );
        assert!(output.contains("visible roots=[unknown]"), "{output}");
        assert!(
            output.contains("cwd_workspace_id=unknown cwd=unknown"),
            "{output}"
        );
    }

    #[test]
    fn workspace_selection_is_explicit_once_and_keeps_path_bytes_after_path_option() {
        let (scope, path, history, workspace_id) = parse_changes_command(
            "/changes --history --workspace linked-repo --path src/same file.rs",
        )
        .unwrap();
        assert_eq!(scope, ChangeScope::Worktree);
        assert!(history);
        assert_eq!(workspace_id.unwrap().as_str(), "linked-repo");
        assert_eq!(path.as_deref(), Some("src/same file.rs"));
        assert!(parse_changes_command("/changes --workspace").is_err());
        assert!(parse_changes_command("/changes --workspace primary --workspace linked").is_err());
    }

    #[test]
    fn skill_prompt_routing_accepts_all_ascii_whitespace_boundaries() {
        assert!(is_skill_input("/skill"));
        assert!(is_skill_input("/skill name task"));
        assert!(is_skill_input("/skill\tname task"));
        assert!(!is_skill_input("/skills"));
        assert!(!is_skill_input("/skillful task"));
    }

    #[test]
    fn approval_scope_hides_internal_mcp_header_mapping_fingerprint() {
        let resources = vec![
            "mcp:weather:https://mcp.example.net/mcp".to_owned(),
            "mcp-header-map-sha256:deadbeef".to_owned(),
        ];
        assert_eq!(
            approval_workspace_scope(&resources),
            "mcp:weather:https://mcp.example.net/mcp"
        );
    }

    #[test]
    fn approval_process_network_disclosure_uses_the_canonical_process_scope() {
        let resources = vec![
            "process: cargo".to_owned(),
            "process_scope:filesystem=host:network=host".to_owned(),
        ];
        assert_eq!(
            approval_network_disclosure(PROCESS_RUN_OPERATION, &resources, &[]),
            ("network scope", "host".to_owned())
        );
    }

    #[test]
    fn mcp_status_lines_are_written_in_order_with_terminal_escaping() {
        let lines = vec!["server project".to_owned(), "tool \u{1b}[31m".to_owned()];
        let mut output = Vec::new();
        render_service_status_lines(&mut output, &lines).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "server project\ntool \\u{001B}[31m\n"
        );
    }

    #[test]
    fn historical_unsettled_tools_do_not_claim_to_be_running() {
        let active_turn = TurnId::new("active-turn").unwrap();
        let historical_turn = TurnId::new("historical-turn").unwrap();
        assert_eq!(
            human_tool_state_label(
                ToolViewState::Pending,
                false,
                &historical_turn,
                Some(&active_turn),
            ),
            "not executed"
        );
        assert_eq!(
            human_tool_state_label(
                ToolViewState::Prepared,
                false,
                &historical_turn,
                Some(&active_turn),
            ),
            "not completed"
        );
        assert_eq!(
            human_tool_state_label(
                ToolViewState::Running,
                false,
                &historical_turn,
                Some(&active_turn),
            ),
            "not completed"
        );
        assert_eq!(
            human_tool_state_label(
                ToolViewState::OutcomeUnknown,
                false,
                &historical_turn,
                Some(&active_turn),
            ),
            "unknown"
        );
        assert_eq!(
            human_tool_state_label(
                ToolViewState::Pending,
                false,
                &active_turn,
                Some(&active_turn),
            ),
            "pending"
        );
        assert_eq!(
            human_tool_state_label(
                ToolViewState::Prepared,
                false,
                &active_turn,
                Some(&active_turn),
            ),
            "prepared"
        );
        assert_eq!(
            human_tool_state_label(
                ToolViewState::Running,
                false,
                &active_turn,
                Some(&active_turn),
            ),
            "running"
        );
    }

    #[test]
    fn verification_compact_summary_reports_capture_gap_once() {
        for (exit_code, conclusion, state, outcome) in [
            (
                0,
                "passed",
                ToolViewState::Succeeded,
                codepursuit_protocol::EffectOutcome::Applied,
            ),
            (
                1,
                "failed",
                ToolViewState::Failed,
                codepursuit_protocol::EffectOutcome::Failed,
            ),
        ] {
            let result = codepursuit_protocol::ToolResult::json(
                serde_json::json!({
                    "schema_version": 1,
                    "sandbox": "guarded",
                    "filesystem": "host",
                    "network": "host",
                    "mutation_coverage": "unmanaged",
                    "termination": "exited",
                    "exit_code": exit_code,
                    "conclusion": conclusion,
                    "basis": "exit_status",
                    "stdout": "",
                    "stdout_truncated": false,
                    "stdout_omitted_bytes": 0,
                    "stdout_capture_end": "eof",
                    "stderr": "",
                    "stderr_truncated": false,
                    "stderr_omitted_bytes": 0,
                    "stderr_capture_end": "drain_deadline"
                })
                .to_string(),
                ToolResultSensitivity::Workspace,
                codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
            )
            .unwrap();
            let turn_id = TurnId::new("verification-gap-turn").unwrap();
            let tool = ToolView {
                turn_id: turn_id.clone(),
                attempt_id: ModelAttemptId::new("verification-gap-attempt").unwrap(),
                tool_call_id: ToolCallId::new("verification-gap-call").unwrap(),
                intent_digest: "verification-gap-digest".to_owned(),
                principal_kind: ToolPrincipalKindView::Builtin,
                principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
                operation: VERIFICATION_RUN_OPERATION.to_owned(),
                arguments:
                    r#"{"schema_version":1,"argv":["/bin/sh","check.sh"],"timeout_ms":2000}"#
                        .to_owned(),
                resources: Vec::new(),
                egress_destinations: Vec::new(),
                effects: Vec::new(),
                approval: None,
                state,
                outcome: Some(CanonicalToolOutcome::Effect(
                    codepursuit_protocol::EffectToolOutcome {
                        effect_id: codepursuit_protocol::EffectId::new("verification-gap-effect")
                            .unwrap(),
                        outcome,
                        result: Some(result),
                    },
                )),
            };
            let item = ProductViewItem {
                ledger_index: 0,
                updated_at: 0,
                content: ProductViewContent::Tool(Box::new(tool)),
            };
            let mut compact = Vec::new();
            render_item(
                &mut io::sink(),
                &mut compact,
                &item,
                Some(&turn_id),
                None,
                None,
                false,
            )
            .unwrap();
            let compact = String::from_utf8(compact).unwrap();
            assert!(
                compact.contains(&format!("verification conclusion: {conclusion}")),
                "{compact}"
            );
            assert_eq!(
                compact
                    .matches("stderr: output incomplete (capture ended: drain_deadline)")
                    .count(),
                1,
                "{compact}"
            );
            assert!(!compact.contains("stdout: output incomplete"), "{compact}");
        }
    }

    #[test]
    fn background_verification_renders_the_launch_in_compact_and_detailed_output() {
        use codepursuit_protocol::{
            EffectId, EffectOutcome, EffectToolOutcome, ToolResult, ToolResultInjectionBoundary,
        };
        use serde_json::json;
        for (state, outcome, result, status, launch) in [
            (
                ToolViewState::Succeeded,
                EffectOutcome::Applied,
                json!({"task_id":"task-gate","state":"running","ready":true}),
                "ok",
                "background task task-gate · running at launch",
            ),
            (
                ToolViewState::Failed,
                EffectOutcome::Failed,
                json!({"state":"failed","ready":false,"termination":"not_started","exit_code":null,
                    "error":"goal_terminal","detail":"a completed or blocked Session Goal Turn cannot start new background work"}),
                "failed",
                "background launch · failed",
            ),
            (
                ToolViewState::OutcomeUnknown,
                EffectOutcome::OutcomeUnknown,
                json!({"state":"outcome_unknown"}),
                "unknown",
                "background launch · outcome_unknown",
            ),
        ] {
            let tool = ToolView {
                turn_id: TurnId::new("launch-turn").unwrap(),
                attempt_id: ModelAttemptId::new("launch-attempt").unwrap(),
                tool_call_id: ToolCallId::new("launch-call").unwrap(),
                intent_digest: "launch-digest".to_owned(),
                principal_kind: ToolPrincipalKindView::Builtin,
                principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
                operation: VERIFICATION_RUN_OPERATION.to_owned(),
                arguments: r#"{"argv":["cargo","test"],"background":true}"#.to_owned(),
                resources: vec![],
                egress_destinations: vec![],
                effects: vec![],
                approval: None,
                state,
                outcome: Some(CanonicalToolOutcome::Effect(EffectToolOutcome {
                    effect_id: EffectId::new("launch-effect").unwrap(),
                    outcome,
                    result: Some(
                        ToolResult::json(
                            result.to_string(),
                            ToolResultSensitivity::Workspace,
                            ToolResultInjectionBoundary::ToolOutput,
                        )
                        .unwrap(),
                    ),
                })),
            };
            let item = ProductViewItem {
                ledger_index: 0,
                updated_at: 0,
                content: ProductViewContent::Tool(Box::new(tool)),
            };
            for detailed in [false, true] {
                let mut output = Vec::new();
                render_item(
                    &mut io::sink(),
                    &mut output,
                    &item,
                    None,
                    None,
                    None,
                    detailed,
                )
                .unwrap();
                let text = String::from_utf8(output).unwrap();
                assert!(
                    text.contains(&format!("[{status}] Start verification · cargo test")),
                    "{text}"
                );
                assert_eq!(text.matches(launch).count(), 1, "{text}");
                for field in ["error", "detail"] {
                    if let Some(value) = result[field].as_str() {
                        assert!(text.contains(value), "{text}");
                    }
                }
                assert!(
                    !text.contains("verification conclusion")
                        && !text.contains("exit")
                        && !text.contains("stdout"),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn tool_details_keep_captured_output_and_withhold_sensitive_results() {
        let turn_id = TurnId::new("process-detail-turn").unwrap();
        let attempt_id = ModelAttemptId::new("process-detail-attempt").unwrap();
        let tool_call_id = ToolCallId::new("process-detail-call").unwrap();
        let stdout = (1..=12)
            .map(|line| format!("line-{line:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = codepursuit_protocol::ToolResult::json(
            serde_json::json!({
                "schema_version": 1,
                "sandbox": "strong",
                "filesystem": "workspace_read_write",
                "network": "denied",
                "mutation_coverage": "unmanaged",
                "termination": "exited",
                "exit_code": 0,
                "stdout": stdout,
                "stdout_truncated": false,
                "stdout_omitted_bytes": 0,
                "stderr": "",
                "stderr_truncated": false,
                "stderr_omitted_bytes": 0
            })
            .to_string(),
            ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        let tool = ToolView {
            turn_id: turn_id.clone(),
            attempt_id,
            tool_call_id,
            intent_digest: "process-detail-digest".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: PROCESS_RUN_OPERATION.to_owned(),
            arguments: r#"{"schema_version":1,"argv":["/bin/true"],"cwd":null,"timeout_ms":2000}"#
                .to_owned(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: Vec::new(),
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id: codepursuit_protocol::EffectId::new("process-detail-effect")
                        .unwrap(),
                    outcome: codepursuit_protocol::EffectOutcome::Applied,
                    result: Some(result),
                },
            )),
        };
        let item = ProductViewItem {
            ledger_index: 0,
            updated_at: 0,
            content: ProductViewContent::Tool(Box::new(tool.clone())),
        };
        let mut compact = Vec::new();
        render_item(
            &mut io::sink(),
            &mut compact,
            &item,
            Some(&turn_id),
            None,
            None,
            false,
        )
        .unwrap();
        let compact = String::from_utf8(compact).unwrap();
        assert!(compact.contains("[ok] Run · /bin/true"), "{compact}");
        assert!(compact.contains("exit 0"), "{compact}");
        assert!(!compact.contains("stdout:"), "{compact}");

        let mut incomplete = tool.clone();
        let Some(CanonicalToolOutcome::Effect(effect)) = incomplete.outcome.as_mut() else {
            unreachable!();
        };
        let mut value: serde_json::Value =
            serde_json::from_str(effect.result.as_ref().unwrap().content().as_str()).unwrap();
        value["stdout_capture_end"] = serde_json::json!("drain_deadline");
        value["stderr_capture_end"] = serde_json::json!("eof");
        effect.result = Some(
            codepursuit_protocol::ToolResult::json(
                value.to_string(),
                ToolResultSensitivity::Workspace,
                codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
            )
            .unwrap(),
        );
        let preview = crate::tool_output::preview(&incomplete);
        assert!(
            preview
                .iter()
                .any(|line| line == "stdout: output incomplete (capture ended: drain_deadline)")
        );
        let incomplete_item = ProductViewItem {
            ledger_index: 1,
            updated_at: 1,
            content: ProductViewContent::Tool(Box::new(incomplete)),
        };
        let mut incomplete_output = Vec::new();
        render_item(
            &mut io::sink(),
            &mut incomplete_output,
            &incomplete_item,
            Some(&turn_id),
            None,
            None,
            false,
        )
        .unwrap();
        let incomplete_output = String::from_utf8(incomplete_output).unwrap();
        assert!(incomplete_output.contains("exit 0"), "{incomplete_output}");
        assert!(
            incomplete_output.contains("stdout: output incomplete (capture ended: drain_deadline)"),
            "{incomplete_output}"
        );

        let mut background = tool.clone();
        background.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: codepursuit_protocol::EffectId::new("process-detail-effect").unwrap(),
                outcome: codepursuit_protocol::EffectOutcome::Applied,
                result: Some(
                    codepursuit_protocol::ToolResult::json(
                        serde_json::json!({
                            "schema_version": 1,
                            "operation": "process.run",
                            "task_id": "task-cli-render",
                            "state": "running",
                            "ready": true,
                            "sandbox": "strong",
                            "filesystem": "workspace_read_write",
                            "network": "denied",
                            "timeout_ms": 30000,
                            "mutation_coverage": "unmanaged"
                        })
                        .to_string(),
                        ToolResultSensitivity::Workspace,
                        codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
                    )
                    .unwrap(),
                ),
            },
        ));
        let background_item = ProductViewItem {
            ledger_index: 1,
            updated_at: 1,
            content: ProductViewContent::Tool(Box::new(background)),
        };
        let mut background_output = Vec::new();
        render_item(
            &mut io::sink(),
            &mut background_output,
            &background_item,
            Some(&turn_id),
            None,
            None,
            false,
        )
        .unwrap();
        let background_output = String::from_utf8(background_output).unwrap();
        assert!(
            background_output.contains("background task task-cli-render · running"),
            "{background_output}"
        );
        assert!(!background_output.contains("a successful process has an exit code"));

        let failed_result = codepursuit_protocol::ToolResult::json(
            r#"{"schema_version":1,"operation":"process.run","task_id":"task-cli-start-failed","state":"failed","ready":false,"termination":"not_started","exit_code":null,"sandbox":"strong","filesystem":"workspace_read_write","network":"denied","error":"start_failed","detail":"background process did not start: cwd is missing"}"#,
            ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        let mut failed_background = tool.clone();
        failed_background.arguments =
            r#"{"schema_version":1,"argv":["/bin/sh","watcher.sh"],"background":true}"#.to_owned();
        failed_background.state = ToolViewState::Failed;
        failed_background.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: codepursuit_protocol::EffectId::new("process-detail-failed-effect")
                    .unwrap(),
                outcome: codepursuit_protocol::EffectOutcome::Failed,
                result: Some(failed_result),
            },
        ));
        let failed_item = ProductViewItem {
            ledger_index: 2,
            updated_at: 2,
            content: ProductViewContent::Tool(Box::new(failed_background)),
        };
        let mut failed_details = Vec::new();
        render_item(
            &mut io::sink(),
            &mut failed_details,
            &failed_item,
            Some(&turn_id),
            None,
            None,
            true,
        )
        .unwrap();
        let failed_details = String::from_utf8(failed_details).unwrap();
        assert!(
            failed_details.contains("task-cli-start-failed"),
            "{failed_details}"
        );
        assert!(failed_details.contains("failed"), "{failed_details}");
        assert!(failed_details.contains("start_failed"), "{failed_details}");
        assert!(
            failed_details.contains("cwd is missing"),
            "{failed_details}"
        );
        assert!(!failed_details.contains("stdout"), "{failed_details}");
        assert!(!failed_details.contains("exit_code"), "{failed_details}");

        let mut details = Vec::new();
        render_item(
            &mut io::sink(),
            &mut details,
            &item,
            Some(&turn_id),
            None,
            None,
            true,
        )
        .unwrap();
        let details = String::from_utf8(details).unwrap();
        assert!(details.contains("stdout: line-01"), "{details}");
        assert!(details.contains("stdout: line-12"), "{details}");
        assert_eq!(details.matches("stdout: line-").count(), 12, "{details}");

        let mut verification = tool;
        verification.operation = VERIFICATION_RUN_OPERATION.to_owned();
        let result = verification_result(&verification).unwrap();
        let codepursuit_protocol::ToolResultContent::Json(json) = result.content() else {
            unreachable!()
        };
        let mut value: serde_json::Value = serde_json::from_str(json).unwrap();
        value["conclusion"] = serde_json::json!("passed");
        value["stdout_truncated"] = serde_json::json!(true);
        value["stdout_omitted_bytes"] = serde_json::json!(20);
        let result = codepursuit_protocol::ToolResult::json(
            value.to_string(),
            ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        let mut details = Vec::new();
        render_tool_result_details(&mut details, &verification, Some(&result)).unwrap();
        let details = String::from_utf8(details).unwrap();
        assert!(
            details.contains("stdout: … 20 bytes not captured"),
            "{details}"
        );
        assert_eq!(details.matches("stdout: line-").count(), 12, "{details}");

        let sensitive = codepursuit_protocol::ToolResult::json(
            value.to_string(),
            ToolResultSensitivity::Sensitive,
            codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        let mut details = Vec::new();
        render_tool_result_details(&mut details, &verification, Some(&sensitive)).unwrap();
        let details = String::from_utf8(details).unwrap();
        assert!(details.contains("Sensitive output withheld"), "{details}");
        assert!(!details.contains("line-"), "{details}");
    }

    #[test]
    fn review_item_default_output_is_a_summary_instead_of_task_and_raw_json() {
        let usage = (0..5)
            .map(|_| {
                serde_json::json!({
                    "source": "provider_reported",
                    "finality": "final",
                    "input_tokens": 12,
                    "output_tokens": 3,
                    "total_tokens": 15,
                })
            })
            .collect::<Vec<_>>();
        let result = codepursuit_protocol::ToolResult::json(
            serde_json::json!({
                "summary": "Review finding: use the checked baseline",
                "model_requests": 5,
                "usage": usage
            })
            .to_string(),
            ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let review = crate::ReviewView {
            turn_id: TurnId::new("cli-review-turn").unwrap(),
            workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root").unwrap(),
            target: "commit 1111111111111111111111111111111111111111 (root; empty tree)".to_owned(),
            task: "synthesized task must not be dumped by default".to_owned(),
            scope: "commit".to_owned(),
            resolved_base: None,
            resolved_head: Some("1111111111111111111111111111111111111111".to_owned()),
            branch: None,
            selected_paths: vec!["src/lib.rs".to_owned()],
            child_session_id: SessionId::new("cli-review-child").unwrap(),
            provider: "fixture".to_owned(),
            model: "fixture-model".to_owned(),
            state: crate::ReviewStateView::Completed,
            result: Some(result),
        };
        let item = ProductViewItem {
            ledger_index: 1,
            updated_at: 1,
            content: ProductViewContent::Review(Box::new(review)),
        };
        let mut diagnostics = Vec::new();
        render_item(
            &mut io::sink(),
            &mut diagnostics,
            &item,
            None,
            None,
            None,
            false,
        )
        .unwrap();
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(
            diagnostics
                .contains("commit 1111111111111111111111111111111111111111 (root; empty tree)"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("summary: Review finding: use the checked baseline"),
            "{diagnostics}"
        );
        assert!(diagnostics.contains("requests=5"), "{diagnostics}");
        assert!(diagnostics.contains("observations=5/5"), "{diagnostics}");
        assert!(diagnostics.contains("input 60"), "{diagnostics}");
        assert!(diagnostics.contains("output 15"), "{diagnostics}");
        assert!(diagnostics.contains("total 75"), "{diagnostics}");
        assert!(
            !diagnostics.contains("synthesized task must not be dumped"),
            "{diagnostics}"
        );
        assert!(!diagnostics.contains("\"usage\":["), "{diagnostics}");
        assert!(!diagnostics.contains("base=none"), "{diagnostics}");
        assert!(!diagnostics.contains("/review --status"), "{diagnostics}");

        let ProductViewContent::Review(review) = &item.content else {
            unreachable!()
        };
        let mut review = (**review).clone();
        let head = "1111111111111111111111111111111111111111";
        let base = "2222222222222222222222222222222222222222";
        review.target = format!("commit {head} (first parent {base})");
        review.resolved_base = Some(base.to_owned());
        let mut parent_output = Vec::new();
        render_review_item(&mut parent_output, &review).unwrap();
        let parent_output = String::from_utf8(parent_output).unwrap();
        assert_eq!(parent_output.matches(head).count(), 1, "{parent_output}");
        assert_eq!(parent_output.matches(base).count(), 1, "{parent_output}");

        let ancestor = "3333333333333333333333333333333333333333";
        review.target = format!(
            "branch merge-base: base main ({base}); baseline {ancestor} -> head topic ({head})"
        );
        review.scope = "branch".to_owned();
        review.resolved_base = Some(ancestor.to_owned());
        let child = format!("research-{}", "d".repeat(64));
        review.child_session_id = SessionId::new(&child).unwrap();
        review.branch = Some(codepursuit_protocol::ReviewBranchTarget {
            base_ref: "main".to_owned(),
            head_ref: "topic".to_owned(),
            comparison: codepursuit_protocol::ReviewComparisonMode::MergeBase,
            base_ref_commit: base.to_owned(),
        });
        let mut branch_output = Vec::new();
        render_review_item(&mut branch_output, &review).unwrap();
        let branch_output = String::from_utf8(branch_output).unwrap();
        assert!(branch_output.contains(&review.target), "{branch_output}");
        assert!(!branch_output.contains("first parent"), "{branch_output}");
        assert!(
            branch_output.contains(&format!("/review --status {child}")),
            "{branch_output}"
        );

        review.target = "worktree".to_owned();
        review.scope = "worktree".to_owned();
        review.resolved_base = Some("abc123".to_owned());
        review.resolved_head = None;
        review.branch = None;
        let mut worktree_output = Vec::new();
        render_review_item(&mut worktree_output, &review).unwrap();
        let worktree_output = String::from_utf8(worktree_output).unwrap();
        assert!(
            worktree_output
                .contains("worktree · workspace=review-test-root · scope=worktree · base=abc123"),
            "{worktree_output}"
        );
        assert!(
            !worktree_output.contains("/review --status"),
            "{worktree_output}"
        );
    }

    #[test]
    fn local_review_output_shows_recheck_command_and_live_evidence() {
        let child = format!("research-{}", "d".repeat(64));
        let mut content = serde_json::json!({
            "summary": "Review finding",
            "mutable_patch_coverage": {"patches": [], "omitted_patches": 0}
        });
        let make_result = |content: &serde_json::Value| {
            codepursuit_protocol::ToolResult::json(
                content.to_string(),
                ToolResultSensitivity::Workspace,
                codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
            )
            .unwrap()
        };
        let mut review = crate::ReviewView {
            turn_id: TurnId::new("recheck-cli-render-turn").unwrap(),
            workspace_id: codepursuit_protocol::WorkspaceId::new("review-root").unwrap(),
            target: "staged".to_owned(),
            task: "review".to_owned(),
            scope: "staged".to_owned(),
            resolved_base: None,
            resolved_head: None,
            branch: None,
            selected_paths: vec!["tracked.rs".to_owned()],
            child_session_id: SessionId::new(&child).unwrap(),
            provider: "fixture".to_owned(),
            model: "fixture".to_owned(),
            state: crate::ReviewStateView::Completed,
            result: Some(make_result(&content)),
        };
        let mut output = Vec::new();
        render_review_item(&mut output, &review).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.contains(&format!("/review --recheck {child}")),
            "{output}"
        );

        content["recheck_file_coverage"] = serde_json::json!({
            "files": [{"path": "tracked.rs", "kind": "complete", "read_version": "sha256:abc",
                       "read_bytes": 5, "size_bytes": 5}],
            "omitted_files": 1
        });
        review.target = "Recheck · staged".to_owned();
        review.result = Some(make_result(&content));
        let mut output = Vec::new();
        render_review_item(&mut output, &review).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.contains("Live Workspace files read during this recheck"),
            "{output}"
        );
        assert!(
            output.contains("\"tracked.rs\" · complete 5/5 bytes"),
            "{output}"
        );
        assert!(
            output.contains("Omitted recheck file entries: 1"),
            "{output}"
        );
        assert!(output.contains(&format!("--research {child}")), "{output}");
        assert!(!output.contains("/review --recheck"), "{output}");
    }

    #[test]
    fn historical_review_file_evidence_is_visible_in_normal_cli_output() {
        let child = format!("research-{}", "a".repeat(64));
        let path = "src/unsafe\n\u{1b}[31m\u{202e}\t.rs";
        let summary = format!("finding {}\nfinal finding", "detail ".repeat(300));
        let mut content = serde_json::json!({
            "summary": summary,
            "historical_file_coverage": {
                "files": [
                    {"path": path, "selected": true,
                     "head": {"kind": "partial", "read_bytes": 7, "size_bytes": 20},
                     "base": {"kind": "complete", "read_bytes": 11, "size_bytes": 11}},
                    {"path": "context.rs", "selected": false, "head": {"kind": "name_only"}},
                    {"path": "unrecorded.rs", "selected": true}
                ],
                "omitted_paths": 2
            }
        });
        let make_result = |content: &serde_json::Value| {
            codepursuit_protocol::ToolResult::json(
                content.to_string(),
                ToolResultSensitivity::Workspace,
                codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
            )
            .unwrap()
        };
        let mut review = crate::ReviewView {
            turn_id: TurnId::new("coverage-cli-turn").unwrap(),
            workspace_id: codepursuit_protocol::WorkspaceId::new("coverage-root").unwrap(),
            target: "commit head (first parent base)".to_owned(),
            task: "review".to_owned(),
            scope: "commit".to_owned(),
            resolved_base: Some("base".to_owned()),
            resolved_head: Some("head".to_owned()),
            branch: None,
            selected_paths: vec![path.to_owned(), "unrecorded.rs".to_owned()],
            child_session_id: SessionId::new(&child).unwrap(),
            provider: "fixture".to_owned(),
            model: "fixture".to_owned(),
            state: crate::ReviewStateView::Completed,
            result: Some(make_result(&content)),
        };
        let render = |review: &crate::ReviewView| {
            let item = ProductViewItem {
                ledger_index: 1,
                updated_at: 1,
                content: ProductViewContent::Review(Box::new(review.clone())),
            };
            let mut output = Vec::new();
            render_item(&mut io::sink(), &mut output, &item, None, None, None, false).unwrap();
            String::from_utf8(output).unwrap()
        };

        let output = render(&review);
        assert!(output.contains(&format!("selected: {path:?}")), "{output}");
        assert!(output.contains("context: \"context.rs\""), "{output}");
        assert!(
            output.contains(
                "head: partial 7/20 unique bytes · baseline: complete 11/11 unique bytes"
            ),
            "{output}"
        );
        assert!(
            output.contains("head: name only · baseline: no record"),
            "{output}"
        );
        assert!(
            output.contains("head: no record · baseline: no record"),
            "{output}"
        );
        assert!(
            output.contains("successful name matches and content reads"),
            "{output}"
        );
        assert!(output.contains("Omitted paths: 2"), "{output}");
        assert!(
            output.contains(&format!(
                "codepursuit inspect --config CONFIG --research {child}"
            )),
            "{output}"
        );
        assert!(output.contains(&"detail ".repeat(300)), "{output}");
        assert!(output.contains("final finding"), "{output}");
        assert!(
            !output.contains('\u{1b}') && !output.contains('\u{202e}') && !output.contains('\t'),
            "{output}"
        );
        assert!(!output.contains("Historical patch evidence"), "{output}");

        content["historical_file_coverage"]["patches"] = serde_json::json!([
            {"path": null, "diff_version": format!("sha256:{}", "a".repeat(64)),
             "kind": "partial", "read_bytes": 50, "size_bytes": 100,
             "read_ranges": [[20, 50], [80, 100]], "utf8_replacements": 2},
            {"path": path, "diff_version": format!("sha256:{}", "b".repeat(64)),
             "kind": "complete", "read_bytes": 45, "size_bytes": 45,
             "utf8_replacements": 0},
            {"path": "empty-tail.rs", "diff_version": format!("sha256:{}", "c".repeat(64)),
             "kind": "partial", "read_bytes": 0, "size_bytes": 100,
             "read_ranges": [], "utf8_replacements": 0}
        ]);
        content["historical_file_coverage"]["omitted_patches"] = serde_json::json!(3);
        review.result = Some(make_result(&content));
        let output = render(&review);
        let full_patch = output
            .lines()
            .find(|line| line.contains("full comparison"))
            .unwrap();
        assert!(
            full_patch.contains("partial 50/100 bytes · read ranges 20..50, 80..100"),
            "{output}"
        );
        assert!(full_patch.contains("UTF-8 replacements in full patch: 2"));
        assert!(full_patch.contains("version sha256:aaaaaaaaaaaa…"));
        let filtered_patch = output
            .lines()
            .find(|line| line.contains(&format!("path filter: {path:?}")))
            .unwrap();
        assert!(filtered_patch.contains("complete 45/45 bytes"));
        assert!(filtered_patch.contains("version sha256:bbbbbbbbbbbb…"));
        assert!(!filtered_patch.contains("UTF-8 replacements"));
        assert!(
            output.contains(
                "path filter: \"empty-tail.rs\" · partial 0/100 bytes · read ranges none"
            ),
            "{output}"
        );
        assert!(
            output.contains("head: no record · baseline: no record"),
            "{output}"
        );
        assert!(output.contains("Omitted paths: 2"), "{output}");
        assert!(output.contains("Omitted patches: 3"), "{output}");
        assert_eq!(output.matches("Inspect child:").count(), 1, "{output}");
        assert!(
            output.contains(&format!(
                "codepursuit inspect --config CONFIG --research {child}"
            )),
            "{output}"
        );
        assert!(
            !output.contains('\u{1b}') && !output.contains('\u{202e}') && !output.contains('\t'),
            "{output}"
        );

        content["historical_file_coverage"]["patches"] = serde_json::json!([]);
        content["historical_file_coverage"]["omitted_paths"] = serde_json::json!(0);
        review.result = Some(make_result(&content));
        let omitted = render(&review);
        assert!(omitted.contains("No patch evidence listed."), "{omitted}");
        assert!(omitted.contains("Omitted patches: 3"), "{omitted}");
        assert_eq!(omitted.matches("Inspect child:").count(), 1, "{omitted}");

        content["historical_file_coverage"]["omitted_patches"] = serde_json::json!(0);
        review.result = Some(make_result(&content));
        let empty = render(&review);
        assert!(empty.contains("No patch evidence recorded."), "{empty}");
        assert!(!empty.contains("Inspect child:"), "{empty}");

        let coverage = content["historical_file_coverage"].as_object_mut().unwrap();
        coverage.remove("patches");
        coverage.remove("omitted_patches");

        review.resolved_base = None;
        content["historical_file_coverage"]["omitted_paths"] = serde_json::json!(0);
        review.result = Some(make_result(&content));
        let root_output = render(&review);
        assert!(
            root_output.contains("head: partial 7/20 unique bytes"),
            "{root_output}"
        );
        assert!(!root_output.contains("baseline: "), "{root_output}");
        assert!(
            !root_output.contains("Omitted paths:") && !root_output.contains("Inspect child:"),
            "{root_output}"
        );

        content["historical_file_coverage"]["files"] = serde_json::json!([]);
        review.result = Some(make_result(&content));
        assert!(render(&review).contains("No file evidence listed."));
        content
            .as_object_mut()
            .unwrap()
            .remove("historical_file_coverage");
        review.result = Some(make_result(&content));
        let legacy_output = render(&review);
        assert!(legacy_output.contains("final finding"), "{legacy_output}");
        assert!(
            !legacy_output.contains("Historical file evidence")
                && !legacy_output.contains("no record"),
            "{legacy_output}"
        );
    }
}

#[cfg(test)]
mod accepted_attachment_render_tests {
    use super::*;

    #[test]
    fn accepted_history_attachment_render_includes_selected_line_range() {
        let item = ProductViewItem {
            ledger_index: 0,
            updated_at: 0,
            content: ProductViewContent::User {
                turn_id: TurnId::new("cli-range-history-turn").unwrap(),
                text: "review this selection".to_owned(),
                attachments: vec![crate::InputAttachmentView {
                    path: "reference docs/billing policy.md".to_owned(),
                    media_type: "text/plain".to_owned(),
                    size_bytes: 42,
                    digest_sha256: "inspector-only-digest".to_owned(),
                    line_start: Some(4),
                    line_end: Some(9),
                    image_origin: None,
                }],
            },
        };
        let mut diagnostics = Vec::new();
        render_item(
            &mut io::sink(),
            &mut diagnostics,
            &item,
            None,
            None,
            None,
            false,
        )
        .unwrap();
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(
            diagnostics.contains(
                "attachment: reference docs/billing policy.md [L4-L9] · text/plain · 42 B"
            ),
            "{diagnostics}"
        );
        assert!(
            !diagnostics.contains("inspector-only-digest"),
            "{diagnostics}"
        );
    }

    #[test]
    fn accepted_image_history_shows_original_and_transform() {
        let attachment = crate::InputAttachmentView {
            path: "image.png".to_owned(),
            media_type: "image/png".to_owned(),
            size_bytes: 42,
            digest_sha256: "result-digest".to_owned(),
            line_start: None,
            line_end: None,
            image_origin: Some(crate::InputImageOriginView {
                original_digest_sha256: "original-digest".to_owned(),
                original_size_bytes: 84,
                original_media_type: "image/png".to_owned(),
                original_width: 100,
                original_height: 60,
                transform: Some(crate::InputImageTransformView::V1 {
                    crop: Some(crate::InputImageCropView {
                        x: 2,
                        y: 4,
                        width: 80,
                        height: 40,
                    }),
                    fit: Some(crate::InputImageFitView {
                        max_width: 40,
                        max_height: 40,
                    }),
                }),
                result_width: 40,
                result_height: 20,
            }),
        };
        let mut diagnostics = Vec::new();
        render_user_item(&mut diagnostics, "", &[attachment], false).unwrap();
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(diagnostics.contains(
            "image.png · image/png · 42 B · original 100×60 → crop 2,4 80×40 → fit 40×40 → result 40×20"
        ));
        assert!(!diagnostics.contains("original-digest"));
    }
}

#[cfg(test)]
mod plan_render_tests {
    use super::*;

    fn plan(
        turn_id: &str,
        explanation: Option<&str>,
        steps: &[(&str, TaskPlanStepStatusView)],
    ) -> crate::TaskPlanView {
        crate::TaskPlanView {
            turn_id: TurnId::new(turn_id).unwrap(),
            attempt_id: ModelAttemptId::new(format!("{turn_id}-attempt")).unwrap(),
            tool_call_id: ToolCallId::new(format!("{turn_id}-call")).unwrap(),
            explanation: explanation.map(str::to_owned),
            steps: steps
                .iter()
                .map(|(description, status)| crate::TaskPlanStepView {
                    description: (*description).to_owned(),
                    status: *status,
                })
                .collect(),
        }
    }

    #[test]
    fn rewritten_plan_renders_its_new_explanation_and_steps() {
        let previous = plan(
            "plan-rewrite-turn",
            Some("old explanation"),
            &[
                ("old first step", TaskPlanStepStatusView::InProgress),
                ("keep this step", TaskPlanStepStatusView::Pending),
            ],
        );
        let current = plan(
            "plan-rewrite-turn",
            Some("new explanation"),
            &[
                ("new first step", TaskPlanStepStatusView::InProgress),
                ("keep this step", TaskPlanStepStatusView::Pending),
            ],
        );
        let mut output = Vec::new();
        render_task_plan(&mut output, &current, Some(&previous)).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("new explanation"), "{output}");
        assert!(output.contains("[in_progress] new first step"), "{output}");
        assert!(output.contains("[pending] keep this step"), "{output}");
        assert!(!output.contains("old explanation"), "{output}");
    }
}

#[cfg(test)]
pub(crate) mod live_signal_tests {
    use super::*;
    use crate::coding_child::CodingChildPromptBinding;
    use codepursuit_core::InputAttachmentLineRange;
    use std::sync::atomic::AtomicU64;

    #[allow(dead_code)]
    mod plan_implementation_scripted {
        use crate as codepursuit;
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/scripted_tools.rs"
        ));
    }

    fn seed_plan_implementation(runtime: &mut SessionRuntime) {
        use codepursuit_core::{RuntimeProgress, RuntimeStep, TurnTerminalState};
        use codepursuit_protocol::AssistantItemId;
        use codepursuit_storage::SessionCollaborationMode;

        runtime
            .set_collaboration_mode(SessionCollaborationMode::Plan, None)
            .unwrap();
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new("plan-implementation-source-command").unwrap(),
                TurnId::new("plan-implementation-source-turn").unwrap(),
                "Plan the implementation".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the source Plan must start a provider attempt");
        };
        let events = plan_implementation_scripted::text_response_events(
            &attempt_id,
            AssistantItemId::new("plan-implementation-source-item").unwrap(),
            "Preserve the original scope and verify the result.".to_owned(),
        );
        assert!(matches!(
            runtime.complete_provider_step(attempt_id, Ok(events)),
            Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                TurnTerminalState::Committed
            )))
        ));
    }

    #[test]
    fn plan_implementation_owner_reprompts_after_mode_changes() {
        use codepursuit_storage::SessionCollaborationMode;

        let (root, mut runtime) = idle_runtime("plan-implementation-mode-prompts");
        let _root = ReviewTestRoot(root);
        seed_plan_implementation(&mut runtime);
        runtime
            .set_collaboration_mode(SessionCollaborationMode::Build, None)
            .unwrap();
        let queued = queued_test_follow_up(&mut runtime, "later follow-up", Vec::new());
        let cursor = runtime.cursor();
        let mut provider = plan_implementation_scripted::ScriptedProvider::default();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        let (sender, receiver) = mpsc::sync_channel(3);
        sender
            .send(OwnerEvent::Input(CliInput::Line(b"/plan on\n".to_vec())))
            .unwrap();
        sender
            .send(OwnerEvent::Input(CliInput::Line(
                b"/plan implement\n".to_vec(),
            )))
            .unwrap();
        sender.send(OwnerEvent::Eof).unwrap();
        serve_owner(&mut runtime, &mut provider, &mut cli, &sender, &receiver).unwrap();

        assert!(provider.requests.is_empty());
        assert_eq!(runtime.cursor(), cursor);
        assert_eq!(
            runtime.collaboration_mode(),
            SessionCollaborationMode::Build
        );
        assert!(cli.queue_paused);
        assert!(cli.queued_follow_up(&runtime).unwrap().is_none());
        assert_eq!(
            runtime.follow_up_queue().unwrap()[0].queue_id,
            queued.queue_id
        );
        let draft = runtime.input_draft().unwrap().unwrap();
        assert!(
            draft
                .input
                .contains("Preserve the original scope and verify the result.")
        );
        assert_eq!(cli.rejected_input.as_deref(), Some(draft.input.as_str()));
        drop(cli);
        let text = String::from_utf8(diagnostics).unwrap();
        let after_plan = text
            .split_once("Collaboration mode changed for this CLI session: plan; use /plan off to return to Build\n")
            .expect("Plan mode change must be reported")
            .1;
        let (after_plan, after_build) = after_plan
            .split_once("Collaboration mode changed for this CLI session: build; send an implementation request to begin\n")
            .expect("Build mode change must be reported");
        assert!(
            after_plan.contains("Queued follow-ups remain paused.\nYou > "),
            "a Plan mode change must prompt for the next command: {text}"
        );
        assert!(
            after_build.contains("Queued follow-ups remain paused.\nYou > "),
            "the saved implementation draft must leave an input prompt: {text}"
        );
    }

    #[test]
    fn plan_implementation_owner_saves_switches_and_reopens_without_requests() {
        use codepursuit_storage::SessionCollaborationMode;

        let (root, mut runtime) = idle_runtime("plan-implementation-owner");
        let root = ReviewTestRoot(root);
        seed_plan_implementation(&mut runtime);
        let queued = queued_test_follow_up(&mut runtime, "later follow-up", Vec::new());
        let cursor = runtime.cursor();
        let session_id = runtime.projection().session_id().clone();
        let mut provider = plan_implementation_scripted::ScriptedProvider::default();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        let (sender, receiver) = mpsc::sync_channel(2);
        sender
            .send(OwnerEvent::Input(CliInput::Line(
                b"/plan implement\n".to_vec(),
            )))
            .unwrap();
        sender.send(OwnerEvent::Eof).unwrap();
        serve_owner(&mut runtime, &mut provider, &mut cli, &sender, &receiver).unwrap();

        assert!(provider.requests.is_empty());
        assert_eq!(
            runtime.collaboration_mode(),
            SessionCollaborationMode::Build
        );
        assert_eq!(runtime.cursor(), cursor);
        assert!(cli.queue_paused);
        assert!(cli.queued_follow_up(&runtime).unwrap().is_none());
        let queue = runtime.follow_up_queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].queue_id, queued.queue_id);
        let draft = runtime.input_draft().unwrap().unwrap();
        assert!(
            draft
                .input
                .contains("Preserve the original scope and verify the result.")
        );
        assert!(draft.attachments.is_empty());
        assert_eq!(cli.rejected_input.as_deref(), Some(draft.input.as_str()));
        assert!(matches!(
            cli.composer_autosave.status(),
            ComposerAutosaveStatus::Saved { version } if version == draft.version
        ));
        drop(cli);
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(text.contains("nothing was sent"), "{text}");
        assert!(text.contains("/retry"), "{text}");
        drop(runtime);

        let mut reopened = reopen_image_test_runtime(&root.0, session_id);
        let mut provider = plan_implementation_scripted::ScriptedProvider::default();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, reopened.product_view());
        cli.interactive = true;
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.send(OwnerEvent::Eof).unwrap();
        serve_owner(&mut reopened, &mut provider, &mut cli, &sender, &receiver).unwrap();
        assert!(provider.requests.is_empty());
        assert_eq!(reopened.cursor(), cursor);
        assert_eq!(
            reopened.collaboration_mode(),
            SessionCollaborationMode::Build
        );
        assert_eq!(reopened.input_draft().unwrap(), Some(draft.clone()));
        assert!(cli.queue_paused);
        assert_eq!(
            reopened.follow_up_queue().unwrap()[0].queue_id,
            queued.queue_id
        );
        drop(cli);

        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, reopened.product_view());
        cli.interactive = true;
        cli.restore_input_draft(&reopened).unwrap();
        let action = cli
            .line_action(&mut reopened, b"/retry\n".to_vec())
            .unwrap();
        assert!(matches!(
            action,
            OwnerAction::InteractiveCommand {
                command: RuntimeCommand::StartTurn { input, .. },
                source: Some(InputConsumption::Pending { .. }),
                ..
            } if input == draft.input
        ));
        assert!(provider.requests.is_empty());
    }

    #[test]
    fn plan_implementation_preserves_existing_draft_and_attachments() {
        use codepursuit_storage::SessionCollaborationMode;

        for attachment_only in [false, true] {
            let (root, mut runtime) = idle_runtime(if attachment_only {
                "plan-implementation-attachment"
            } else {
                "plan-implementation-draft"
            });
            let _root = ReviewTestRoot(root);
            seed_plan_implementation(&mut runtime);
            let attachment = InputAttachmentSelection::whole_file(
                InputAttachmentPath::new("original.txt").unwrap(),
            );
            let attachments = if attachment_only {
                vec![attachment]
            } else {
                Vec::new()
            };
            runtime
                .save_input_draft(
                    if attachment_only {
                        ""
                    } else {
                        "original draft"
                    }
                    .to_owned(),
                    attachments.clone(),
                )
                .unwrap();
            let original = runtime.input_draft().unwrap();
            let cursor = runtime.cursor();
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
            cli.interactive = true;
            cli.restore_input_draft(&runtime).unwrap();
            assert!(matches!(
                cli.line_action(&mut runtime, b"/plan implement\n".to_vec())
                    .unwrap(),
                OwnerAction::Ignore
            ));
            assert_eq!(runtime.input_draft().unwrap(), original);
            assert_eq!(
                Some(cli.composer_autosave_snapshot(cli.composer_version)),
                original
            );
            assert_eq!(cli.attachments, attachments);
            assert_eq!(runtime.collaboration_mode(), SessionCollaborationMode::Plan);
            assert_eq!(runtime.cursor(), cursor);
        }
    }

    #[test]
    fn plan_implementation_preserves_question_and_recovery_edit() {
        let (_root, mut runtime) = b06_pending_question_runtime("plan-implementation-answer");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        for command in [
            "/plan implement",
            "/plan implement 1",
            "/plan list",
            "/plan show 1",
            "/plan show typo",
            "/plan\tshow 1",
            "  /plan implement 1",
        ] {
            assert!(matches!(
                cli.line_action(&mut runtime, format!("{command}\n").into_bytes())
                    .unwrap(),
                OwnerAction::Ignore
            ));
        }
        assert!(cli.rejected_input.is_none());
        let answer = cli
            .line_action(&mut runtime, b"/answer /plan implement\n".to_vec())
            .unwrap();
        b06_assert_answer(answer, &runtime, "/plan implement");
        drop(cli);
        drop(runtime);

        let (root, mut runtime) = idle_runtime("plan-implementation-recovery-edit");
        let _root = ReviewTestRoot(root);
        seed_plan_implementation(&mut runtime);
        let missing =
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("missing.txt").unwrap());
        let crate::session::EnqueueInputOutcome::Recovered(recovered, _) = runtime
            .enqueue_interactive_follow_up("recovered text".to_owned(), vec![missing], false, None)
            .unwrap()
        else {
            panic!("a missing attachment must retain a recovery item");
        };
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.restore_input_draft(&runtime).unwrap();
        cli.draft_action(
            &mut runtime,
            DraftCommand::Edit(recovered.recovery_id.clone()),
        )
        .unwrap();
        let original = cli.recovery_edit.clone();
        assert!(original.is_some());
        for command in [
            "/plan implement",
            "/plan implement 1",
            "/plan list",
            "/plan show 1",
            "/plan show typo",
            "/plan\tshow 1",
            "  /plan implement 1",
        ] {
            assert!(matches!(
                cli.line_action(&mut runtime, format!("{command}\n").into_bytes())
                    .unwrap(),
                OwnerAction::Ignore
            ));
        }
        assert_eq!(cli.recovery_edit, original);
        assert_eq!(
            runtime
                .resolve_recovered_input(&recovered.recovery_id)
                .unwrap(),
            &recovered
        );
    }

    #[test]
    fn plan_implementation_preserves_pending_material_and_reservation() {
        use crate::session::MaterialSaveOutcome;
        use codepursuit_storage::SessionCollaborationMode;

        let (root, mut runtime) = idle_runtime("plan-implementation-pending-material");
        let root = ReviewTestRoot(root);
        seed_plan_implementation(&mut runtime);
        let connection = rusqlite::Connection::open(root.0.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER plan_implementation_material_failure BEFORE INSERT ON session_input_materials
                 BEGIN SELECT RAISE(ABORT, 'forced material failure'); END;",
            )
            .unwrap();
        assert!(matches!(
            runtime
                .create_input_material("original pending material")
                .unwrap(),
            MaterialSaveOutcome::Pending { .. }
        ));
        let original = runtime.pending_input_material().cloned();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.restore_input_draft(&runtime).unwrap();
        assert!(matches!(
            cli.line_action(&mut runtime, b"/plan implement\n".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(runtime.pending_input_material(), original.as_ref());
        assert!(cli.rejected_input.is_none());
        assert_eq!(runtime.collaboration_mode(), SessionCollaborationMode::Plan);
        drop(cli);
        drop(connection);
        drop(runtime);
        drop(root);

        let (root, mut runtime) = idle_runtime("plan-implementation-unconfirmed-reservation");
        let root = ReviewTestRoot(root);
        seed_plan_implementation(&mut runtime);
        let connection = rusqlite::Connection::open(root.0.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE plan_implementation_parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE plan_implementation_child(id INTEGER REFERENCES plan_implementation_parent(id) DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER plan_implementation_reservation_failure AFTER INSERT ON recovered_inputs
                 BEGIN INSERT INTO plan_implementation_child VALUES (1); END;",
            )
            .unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.restore_input_draft(&runtime).unwrap();
        assert!(matches!(
            cli.semantic_input(&mut runtime, "original request".to_owned(), false)
                .unwrap(),
            OwnerAction::Ignore
        ));
        let original = runtime
            .unconfirmed_input_reservation()
            .unwrap()
            .input
            .clone();
        let cursor = runtime.cursor();
        assert!(matches!(
            cli.line_action(&mut runtime, b"/plan implement\n".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(
            runtime.unconfirmed_input_reservation().unwrap().input,
            original
        );
        assert_eq!(cli.rejected_input.as_deref(), Some("original request"));
        assert_eq!(runtime.collaboration_mode(), SessionCollaborationMode::Plan);
        assert_eq!(runtime.cursor(), cursor);
    }

    #[test]
    fn plan_implementation_failed_save_keeps_plan_and_candidate() {
        use codepursuit_storage::SessionCollaborationMode;

        let (root, mut runtime) = idle_runtime("plan-implementation-save-failure");
        let root = ReviewTestRoot(root);
        seed_plan_implementation(&mut runtime);
        let cursor = runtime.cursor();
        let connection = rusqlite::Connection::open(root.0.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER plan_implementation_save_failure BEFORE INSERT ON session_input_drafts
                 BEGIN SELECT RAISE(ABORT, 'forced implementation draft save failure'); END;",
            )
            .unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.restore_input_draft(&runtime).unwrap();
        assert!(matches!(
            cli.line_action(&mut runtime, b"/plan implement\n".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        let candidate = cli.rejected_input.clone().unwrap();
        assert!(candidate.contains("Preserve the original scope and verify the result."));
        assert!(matches!(
            cli.composer_autosave.status(),
            ComposerAutosaveStatus::Failed { .. }
        ));
        assert_eq!(runtime.collaboration_mode(), SessionCollaborationMode::Plan);
        assert_eq!(runtime.cursor(), cursor);
        assert!(runtime.input_draft().unwrap().is_none());

        connection
            .execute_batch("DROP TRIGGER plan_implementation_save_failure;")
            .unwrap();
        cli.draft_action(&mut runtime, DraftCommand::Save).unwrap();
        assert_eq!(runtime.input_draft().unwrap().unwrap().input, candidate);
        assert_eq!(runtime.collaboration_mode(), SessionCollaborationMode::Plan);
        drop(cli);
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(
            text.contains("forced implementation draft save failure"),
            "{text}"
        );
    }

    #[test]
    fn plan_implementation_mode_persistence_failure_keeps_saved_draft() {
        use codepursuit_storage::SessionCollaborationMode;

        let (root, mut runtime) = idle_runtime("plan-implementation-mode-failure");
        let root = ReviewTestRoot(root);
        seed_plan_implementation(&mut runtime);
        let session_id = runtime.projection().session_id().clone();
        let cursor = runtime.cursor();
        let connection = rusqlite::Connection::open(root.0.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER plan_implementation_mode_failure BEFORE UPDATE OF descriptor_json ON runtime_sessions
                 BEGIN SELECT RAISE(ABORT, 'forced mode persistence failure'); END;",
            )
            .unwrap();
        let mut provider = plan_implementation_scripted::ScriptedProvider::default();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        let (sender, receiver) = mpsc::sync_channel(1);
        sender
            .send(OwnerEvent::Input(CliInput::Line(
                b"/plan implement\n".to_vec(),
            )))
            .unwrap();
        let error =
            serve_owner(&mut runtime, &mut provider, &mut cli, &sender, &receiver).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("forced mode persistence failure")
        );
        assert!(provider.requests.is_empty());
        let draft = runtime.input_draft().unwrap().unwrap();
        assert!(
            draft
                .input
                .contains("Preserve the original scope and verify the result.")
        );
        assert_eq!(runtime.cursor(), cursor);
        drop(cli);
        connection
            .execute_batch("DROP TRIGGER plan_implementation_mode_failure;")
            .unwrap();
        drop(connection);
        drop(runtime);
        let reopened = reopen_image_test_runtime(&root.0, session_id);
        assert_eq!(
            reopened.collaboration_mode(),
            SessionCollaborationMode::Plan
        );
        assert_eq!(reopened.input_draft().unwrap(), Some(draft));
        assert_eq!(reopened.cursor(), cursor);
    }

    fn coding_child_approval(parent_session_id: SessionId) -> CodingChildPrompt {
        let parent = crate::coding_child::CodingChildLaunchBinding {
            parent_session_id,
            parent_turn_id: TurnId::new("parent-turn").unwrap(),
            parent_attempt_id: ModelAttemptId::new("parent-attempt").unwrap(),
            parent_tool_call_id: ToolCallId::new("parent-coding-call").unwrap(),
            parent_intent_digest: IntentDigest::new("sha256:parent").unwrap(),
            parent_effect_id: codepursuit_protocol::EffectId::new("parent-effect").unwrap(),
        };
        CodingChildPrompt {
            binding: CodingChildPromptBinding {
                parent,
                child_session_id: SessionId::new("coding-child-test").unwrap(),
                child_turn_id: TurnId::new("child-turn").unwrap(),
                child_revision: codepursuit_protocol::Revision(2),
                child_tool_call_id: ToolCallId::new("child-approval-call").unwrap(),
                child_intent_digest: IntentDigest::new("sha256:child").unwrap(),
                approval_id: codepursuit_protocol::ApprovalId::new("coding-child-test-approval")
                    .unwrap(),
            },
            operation: "workspace.write".to_owned(),
            resources: vec!["workspace:managed-write".to_owned()],
            egress: Vec::new(),
            risk: "managed Workspace modification".to_owned(),
            managed_edit_preview: Some("notes.md: add one line".to_owned()),
            command_arguments: Some("argv: /bin/true\ncwd: .\ntimeout: 2000 ms".to_owned()),
        }
    }

    fn context(
        attempt_id: ModelAttemptId,
        kind: ContextDispatchKindView,
        active: bool,
    ) -> crate::ContextWindowView {
        crate::ContextWindowView {
            attempt_id,
            kind,
            active,
            compiled_bytes: 128,
            image_bytes: 0,
            budget_bytes: 256,
            budget_assessment: None,
            usage: Vec::new(),
        }
    }

    fn view(context: crate::ContextWindowView) -> ProductView {
        let config =
            crate::ProductConfig::from_json(include_str!("../examples/config.v2.json")).unwrap();
        let mut view = ProductView::new(
            &codepursuit_core::SessionState::new(config.session_id().clone()),
            &[],
            EventSequence(0),
        );
        view.last_context = Some(context);
        view
    }

    fn adapter<'a>(
        output: &'a mut Vec<u8>,
        diagnostics: &'a mut Vec<u8>,
        view: ProductView,
    ) -> CliAdapter<'a> {
        let (changes_sender, _changes_receiver) = mpsc::sync_channel(1);
        CliAdapter {
            models_loading: false,
            pending_model_discovery: None,
            output,
            diagnostics,
            view,
            one_turn: false,
            session_command: false,
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: false,
            local_config_display: None,
            configuration_adoption: false,
            pending_configuration: None,
            prepared_configuration: None,
            attachments: Vec::new(),
            pending_submission: None,
            pending_queued_start: None,
            rejected_input: None,
            last_input_failed: false,
            composer_version: 0,
            composer_autosave: ComposerAutosave::new(0),
            reservation_paused_composer_autosave: false,
            recovery_autosave: ComposerAutosave::new(0),
            shell_composer_input: None,
            recovery_edit: None,
            recovery_edit_loaded: false,
            unsubmitted: None,
            unconfirmed_unsubmitted: None,
            follow_ups: VecDeque::new(),
            queue_paused: false,
            session_drafts: HashMap::new(),
            fork_requests: None,
            input_draft_loaded: false,
            skip_input_draft_saving: false,
            exit_after_interrupt: false,
            background_interrupt_pending: false,
            waiting_for_verification: false,
            run_input_failure: None,
            exit: None,
            approval_focus: approval::ApprovalFocus::default(),
            last_prompt: None,
            last_json_revision: None,
            input_closed: false,
            last_terminal_status: None,
            last_permission_review: None,
            last_activity: None,
            reduced_motion: false,
            live_attempt: None,
            commentary: None,
            live_text: String::new(),
            live_line_open: false,
            activity_tick_enabled: Arc::new(AtomicBool::new(false)),
            autosave_tick_enabled: Arc::new(AtomicBool::new(false)),
            task_wait: LocalTaskWait::default(),
            provider_activity: None,
            changes_sender,
            changes_worker: None,
            changes_generation: 0,
            file_check_worker: None,
            file_check_pending: None,
            review_preflight_active: false,
            coding_child_prompt: None,
            coding_child_response_pending: false,
            coding_child_submitted_response: None,
            background_coding_submitted_responses: HashMap::new(),
            pending_local_shell: None,
            rendered_local_shells: HashSet::new(),
            local_shell_live_tail: None,
        }
    }

    fn idle_runtime(label: &str) -> (std::path::PathBuf, SessionRuntime) {
        idle_runtime_with_policy(
            label,
            crate::BuiltinToolPolicy::ReadOnly,
            crate::SessionApproval::Deny,
        )
    }

    fn stdin_material_options(prompt: &str) -> CliOptions {
        CliOptions {
            prompt: Some(prompt.to_owned()),
            attachments: Vec::new(),
            interactive: false,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: false,
            local_config_display: None,
        }
    }

    fn run_stdin_material_owner<P: CancellableProviderPort>(
        runtime: &mut SessionRuntime,
        provider: &mut P,
        options: CliOptions,
        text: String,
        diagnostics: &mut dyn Write,
    ) -> io::Result<RunExit> {
        with_cli_input(
            io::Cursor::new(Vec::<u8>::new()),
            options,
            |pump, options| {
                serve_cli_on_pump(
                    runtime,
                    provider,
                    &mut Vec::new(),
                    diagnostics,
                    CliStart {
                        options,
                        configuration_adoption: true,
                        invocation: CliInvocation::Run {
                            stdin_material: Some(text),
                        },
                    },
                    pump,
                )
                .map(|(exit, _)| exit)
            },
        )
    }

    #[test]
    fn stdin_material_owner_preserves_instruction_file_and_chunked_source() {
        use codepursuit_core::{ContextFragmentContent, ProviderRequest};

        let (root, mut runtime) = idle_runtime("stdin-material-owner");
        let root = ReviewTestRoot(root);
        std::fs::write(root.0.join("notes.txt"), b"file attachment\r\n").unwrap();
        let material = format!(
            "{}中\r\nlast line\n",
            "x".repeat(MAX_CONTEXT_FRAGMENT_BYTES - 1)
        );
        let prompt = "/explain the build failure";
        let mut options = stdin_material_options(prompt);
        options
            .attachments
            .push(InputAttachmentPath::new("notes.txt").unwrap());
        let mut provider = plan_implementation_scripted::ScriptedProvider::default();
        let mut diagnostics = Vec::new();
        let result = run_stdin_material_owner(
            &mut runtime,
            &mut provider,
            options,
            material.clone(),
            &mut diagnostics,
        )
        .unwrap();
        assert_eq!(
            result,
            RunExit::Success,
            "{}",
            String::from_utf8_lossy(&diagnostics)
        );
        assert_eq!(provider.requests.len(), 1);
        let ProviderRequest::Start { context, .. } = &provider.requests[0] else {
            panic!("first request must start the Turn");
        };
        let (request_text, attachments) = context
            .fragments()
            .iter()
            .find_map(|fragment| match fragment.content() {
                ContextFragmentContent::UserInput { text, attachments } => {
                    Some((text, attachments))
                }
                _ => None,
            })
            .expect("request contains user input");
        assert_eq!(request_text.as_str(), prompt);
        let saved = runtime.input_materials().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(
            runtime.input_material_text(&saved[0].material_id).unwrap(),
            material
        );
        assert_eq!(attachments.len(), 3);
        assert_eq!(attachments[0].display_name(), "notes.txt");
        assert_eq!(attachments[0].bytes(), b"file attachment\r\n");
        for (index, attachment) in attachments[1..].iter().enumerate() {
            assert_eq!(
                attachment.display_name(),
                format!("material:{}#{}", saved[0].material_id, index + 1)
            );
            assert!(attachment.bytes().len() <= MAX_CONTEXT_FRAGMENT_BYTES);
            assert!(std::str::from_utf8(attachment.bytes()).is_ok());
        }
        let reconstructed = attachments[1..]
            .iter()
            .flat_map(|attachment| attachment.bytes().iter().copied())
            .collect::<Vec<_>>();
        assert_eq!(reconstructed.as_slice(), material.as_bytes());
        drop(runtime);
    }

    #[test]
    fn stdin_material_insert_failure_reports_identity_before_owner_or_provider() {
        let (root, mut runtime) = idle_runtime("stdin-material-insert-failure");
        let root = ReviewTestRoot(root);
        let connection = rusqlite::Connection::open(root.0.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_stdin_material BEFORE INSERT ON session_input_materials \
                 BEGIN SELECT RAISE(ABORT, 'fixture stdin insert failed'); END;",
            )
            .unwrap();
        let mut provider = plan_implementation_scripted::ScriptedProvider::default();
        let error = run_stdin_material_owner(
            &mut runtime,
            &mut provider,
            stdin_material_options("explain the log"),
            "original material\r\n".to_owned(),
            &mut Vec::new(),
        )
        .unwrap_err();
        let pending = runtime
            .pending_input_material()
            .expect("failed candidate retained");
        assert!(!pending.outcome_unknown);
        assert!(pending.reason.contains("fixture stdin insert failed"));
        let message = error.to_string();
        assert!(message.contains(&pending.material_id), "{message}");
        assert!(message.contains("save failed"), "{message}");
        assert!(message.contains("fixture stdin insert failed"), "{message}");
        assert!(runtime.input_materials().unwrap().is_empty());
        assert!(runtime.projection().current_turn().is_none());
        assert_eq!(runtime.product_view().ledger_entries, 0);
        assert!(provider.requests.is_empty());
        drop(connection);
        drop(runtime);
    }

    #[test]
    fn stdin_material_obeys_context_budget_and_remains_available_after_reopen() {
        let (root, mut runtime) = idle_runtime("stdin-material-budget");
        let root = ReviewTestRoot(root);
        let session_id = runtime.projection().session_id().clone();
        let material = "x".repeat(codepursuit_core::DEFAULT_CONTEXT_BUDGET_BYTES + 1);
        let mut provider = plan_implementation_scripted::ScriptedProvider::default();
        let mut diagnostics = Vec::new();
        let exit = run_stdin_material_owner(
            &mut runtime,
            &mut provider,
            stdin_material_options("explain the log"),
            material.clone(),
            &mut diagnostics,
        )
        .unwrap();
        assert_eq!(
            exit,
            RunExit::Failed,
            "{}",
            String::from_utf8_lossy(&diagnostics)
        );
        assert!(provider.requests.is_empty());
        assert!(runtime.projection().current_turn().is_none());
        let saved = runtime.input_materials().unwrap();
        assert_eq!(saved.len(), 1);
        let id = saved[0].material_id.clone();
        let blob = saved[0].source_blob.clone();
        assert_eq!(runtime.input_material_text(&id).unwrap(), material);
        drop(runtime);
        let reopened = reopen_image_test_runtime(&root.0, session_id);
        assert_eq!(reopened.input_materials().unwrap()[0].source_blob, blob);
        assert_eq!(reopened.input_material_text(&id).unwrap(), material);
        drop(reopened);
    }

    fn image_test_png() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 2);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&[255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 0, 0, 0, 0, 255, 255])
                .unwrap();
            writer.finish().unwrap();
        }
        bytes
    }

    fn reopen_image_test_runtime(root: &std::path::Path, session_id: SessionId) -> SessionRuntime {
        let config =
            crate::ProductConfig::from_json(include_str!("../examples/config.v2.json")).unwrap();
        let descriptor = codepursuit_storage::SessionDescriptor::new(
            config.provider_target().clone(),
            r#"{"schema_version":1}"#,
        )
        .unwrap();
        SessionRuntime::open(
            root.join("runtime.db"),
            root,
            session_id,
            config.workspace_id().clone(),
            &descriptor,
            crate::BuiltinToolPolicy::ReadOnly,
            crate::SessionApproval::Deny,
            crate::WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap()
    }

    #[test]
    fn session_name_cli_commands_survive_reopen_without_dispatch_or_draft_loss() {
        let (root, mut runtime) = idle_runtime("session-name-cli");
        let root = ReviewTestRoot(root);
        let attachment =
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("draft.txt").unwrap());
        runtime
            .save_input_draft("/tmp/ordinary draft".to_owned(), vec![attachment.clone()])
            .unwrap();
        runtime
            .enqueue_follow_up("paused follow-up".to_owned(), Vec::new(), false)
            .unwrap();
        let draft = runtime.input_draft().unwrap();
        let queue = runtime.follow_up_queue().unwrap();
        let session_id = runtime.projection().session_id().clone();
        let cursor = runtime.cursor();
        let records = runtime.records().to_vec();
        let mut provider = StartupNoRequests::default();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        let (sender, receiver) = mpsc::sync_channel(4);
        for line in [
            "/rename  审查报告  \n".to_owned(),
            "/rename\n".to_owned(),
            format!("/rename {}\n", "x".repeat(201)),
        ] {
            sender
                .send(OwnerEvent::Input(CliInput::Line(line.into_bytes())))
                .unwrap();
        }
        sender.send(OwnerEvent::Eof).unwrap();
        serve_owner(&mut runtime, &mut provider, &mut cli, &sender, &receiver).unwrap();
        assert_eq!(runtime.session_name().unwrap().as_deref(), Some("审查报告"));
        assert_eq!(runtime.input_draft().unwrap(), draft);
        assert_eq!(runtime.follow_up_queue().unwrap(), queue);
        assert_eq!(runtime.cursor(), cursor);
        assert_eq!(runtime.records(), records);
        assert!(runtime.projection().current_turn().is_none());
        drop(cli);
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(text.contains("Session name set: 审查报告"), "{text}");
        assert!(text.contains("Session name: 审查报告"), "{text}");
        assert!(text.contains("Could not change Session name:"), "{text}");
        drop(runtime);

        let mut reopened = reopen_image_test_runtime(&root.0, session_id.clone());
        assert_eq!(
            reopened.session_name().unwrap().as_deref(),
            Some("审查报告")
        );
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, reopened.product_view());
        cli.interactive = true;
        let (sender, receiver) = mpsc::sync_channel(2);
        sender
            .send(OwnerEvent::Input(CliInput::Line(
                b"/rename --clear\n".to_vec(),
            )))
            .unwrap();
        sender.send(OwnerEvent::Eof).unwrap();
        serve_owner(&mut reopened, &mut provider, &mut cli, &sender, &receiver).unwrap();
        assert_eq!(reopened.session_name().unwrap(), None);
        assert_eq!(reopened.input_draft().unwrap(), draft);
        assert_eq!(reopened.follow_up_queue().unwrap(), queue);
        assert_eq!(reopened.cursor(), cursor);
        assert_eq!(reopened.records(), records);
        assert_eq!(provider.preparations.load(Ordering::Relaxed), 0);
        assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
        drop(cli);
        assert!(
            String::from_utf8(diagnostics)
                .unwrap()
                .contains("Session name cleared.")
        );
        drop(reopened);
        let reopened = reopen_image_test_runtime(&root.0, session_id);
        assert_eq!(reopened.session_name().unwrap(), None);
        assert_eq!(reopened.input_draft().unwrap(), draft);
        assert_eq!(reopened.cursor(), cursor);
    }

    #[test]
    fn template_prepares_saved_ordinary_draft_without_dispatch_or_skill_recapture() {
        let (root, mut runtime) = idle_runtime("template-ordinary-snapshot");
        let root = ReviewTestRoot(root);
        let skill = root.0.join(".agents/skills/cli-template/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(
            &skill,
            "---\nname: cli-template\ndescription: Prepare a draft.\n---\nReview $1 with $ARGUMENTS.\n! keep this text\n",
        )
        .unwrap();
        std::fs::write(root.0.join("kept.txt"), b"selected attachment\n").unwrap();
        let attachment =
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("kept.txt").unwrap());
        runtime
            .save_input_draft("previous draft".to_owned(), vec![attachment.clone()])
            .unwrap();
        let session_id = runtime.projection().session_id().clone();
        let actual_source = runtime
            .workspace_handle()
            .root_path()
            .join(".agents/skills/cli-template/SKILL.md");
        let mut provider = StartupNoRequests::default();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.restore_input_draft(&runtime).unwrap();
        let previous_version = cli.composer_version;
        let preview = b"/template --preview cli-template 'inspect only'\n";
        assert!(matches!(
            cli.line_action(&mut runtime, preview.to_vec()).unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(cli.rejected_input.as_deref(), Some("previous draft"));
        assert_eq!(cli.attachments, vec![attachment.clone()]);
        assert_eq!(cli.composer_version, previous_version);

        let line = b"/template cli-template 'spaced value' extra\n";

        assert!(matches!(
            cli.line_action(&mut runtime, line.to_vec()).unwrap(),
            OwnerAction::Ignore
        ));
        let prepared = cli.rejected_input.clone().unwrap();
        let (source, body) = prepared
            .strip_prefix("Skill template: cli-template (")
            .unwrap()
            .split_once(")\n\n")
            .unwrap();
        assert!(source.starts_with("Workspace: "), "{source}");
        assert!(
            source.contains(".agents/skills/cli-template/SKILL.md"),
            "{source}"
        );
        assert!(
            body.contains("Review spaced value with 'spaced value' extra."),
            "{body}"
        );
        assert!(body.contains("! keep this text"), "{body}");
        assert_eq!(cli.attachments, vec![attachment.clone()]);
        assert_eq!(cli.composer_version, previous_version + 1);
        assert!(runtime.projection().current_turn().is_none());
        assert!(runtime.follow_up_queue().unwrap().is_empty());

        assert!(matches!(
            cli.line_action(&mut runtime, b"/template missing\n".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(cli.rejected_input.as_deref(), Some(prepared.as_str()));
        assert_eq!(cli.attachments, vec![attachment.clone()]);
        assert_eq!(cli.composer_version, previous_version + 1);

        let (sender, receiver) = mpsc::sync_channel(2);
        sender
            .send(OwnerEvent::Input(CliInput::Line(line.to_vec())))
            .unwrap();
        sender.send(OwnerEvent::Eof).unwrap();
        serve_owner(&mut runtime, &mut provider, &mut cli, &sender, &receiver).unwrap();
        assert_eq!(provider.preparations.load(Ordering::Relaxed), 0);
        assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
        assert!(runtime.projection().current_turn().is_none());
        assert!(runtime.follow_up_queue().unwrap().is_empty());
        let saved = runtime.input_draft().unwrap().unwrap();
        assert_eq!(saved.input, prepared);
        assert_eq!(saved.attachments, vec![attachment.clone()]);
        drop(cli);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(diagnostics.contains(&format!(
            "Template source: Workspace: {}",
            actual_source.display()
        )));
        assert!(diagnostics.contains("Draft unchanged"));
        assert!(diagnostics.contains("Review inspect only with 'inspect only'."));
        assert!(diagnostics.contains("workspace.read"));
        assert!(diagnostics.contains(&prepared));
        assert!(diagnostics.contains("/retry when idle"));
        assert!(diagnostics.contains("Could not prepare template:"));
        drop(runtime);

        std::fs::write(
            &skill,
            "---\nname: cli-template\ndescription: Changed.\n---\nChanged after preparation.\n",
        )
        .unwrap();
        let mut runtime = reopen_image_test_runtime(&root.0, session_id);
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.restore_input_draft(&runtime).unwrap();
        assert_eq!(cli.rejected_input.as_deref(), Some(prepared.as_str()));
        assert_eq!(cli.attachments, vec![attachment.clone()]);
        std::fs::remove_file(&skill).unwrap();

        let action = cli.line_action(&mut runtime, b"/retry\n".to_vec()).unwrap();
        let OwnerAction::InteractiveCommand {
            command:
                RuntimeCommand::StartTurn {
                    command_id,
                    turn_id,
                    input,
                    attachments,
                    ..
                },
            source,
            ..
        } = action
        else {
            panic!("explicit retry must reserve the prepared ordinary draft");
        };
        assert_eq!(input, prepared);
        assert_eq!(attachments, vec![attachment]);
        let codepursuit_core::RuntimeStep::ProviderDispatch { request, .. } = runtime
            .start_turn_step_with_consumption(command_id, turn_id, input, attachments, source)
            .unwrap()
        else {
            panic!("explicit retry must produce a normal Provider request");
        };
        let context = match request {
            codepursuit_core::ProviderRequest::Start { context, .. }
            | codepursuit_core::ProviderRequest::Continue { context, .. } => context,
            codepursuit_core::ProviderRequest::NativeContinuation { .. } => {
                panic!("expected a compiled context request")
            }
        };
        let (text, attachments) = context
            .fragments()
            .iter()
            .find_map(|fragment| match fragment.content() {
                codepursuit_core::ContextFragmentContent::UserInput { text, attachments } => {
                    Some((text, attachments))
                }
                _ => None,
            })
            .expect("the request includes the prepared ordinary input");
        assert_eq!(text, &prepared);
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].bytes(), b"selected attachment\n");
    }

    #[test]
    fn template_does_not_answer_a_pending_question_or_replace_its_composer() {
        let (root, mut runtime) = b06_pending_question_runtime("template-pending-question");
        let skill = root.0.join(".agents/skills/cli-template/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(
            skill,
            "---\nname: cli-template\ndescription: Prepare a draft.\n---\nA valid template.\n",
        )
        .unwrap();
        let question = runtime
            .product_view()
            .runtime
            .turn
            .unwrap()
            .pending_interaction
            .unwrap();
        let cursor = runtime.cursor();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.rejected_input = Some("original draft".to_owned());
        let attachment =
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("kept.txt").unwrap());
        cli.attachments = vec![attachment.clone()];
        let version = cli.composer_version;

        assert!(matches!(
            cli.line_action(&mut runtime, b"/template cli-template\n".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(cli.rejected_input.as_deref(), Some("original draft"));
        assert_eq!(cli.attachments, vec![attachment]);
        assert_eq!(cli.composer_version, version);
        assert_eq!(runtime.cursor(), cursor);
        let still_pending = runtime
            .product_view()
            .runtime
            .turn
            .unwrap()
            .pending_interaction
            .unwrap();
        assert_eq!(still_pending.tool_call_id, question.tool_call_id);
        assert_eq!(still_pending.intent_digest, question.intent_digest);
        drop(cli);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(diagnostics.contains("Resolve the pending approval or question"));
    }

    #[test]
    fn image_command_keeps_candidate_through_save_failure_and_reopen() {
        for unknown in [false, true] {
            let (root, mut runtime) = idle_runtime(if unknown {
                "image-composer-unknown"
            } else {
                "image-composer-failed"
            });
            let root = ReviewTestRoot(root);
            let png = image_test_png();
            std::fs::write(root.0.join("image.png"), &png).unwrap();
            let session_id = runtime.projection().session_id().clone();
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
            cli.interactive = true;
            cli.restore_input_draft(&runtime).unwrap();
            cli.line_action(&mut runtime, b"/attach image.png".to_vec())
                .unwrap();
            cli.line_action(&mut runtime, b"/attach other.txt".to_vec())
                .unwrap();
            cli.save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
                .unwrap();
            let before = runtime.input_draft().unwrap().unwrap();

            cli.line_action(&mut runtime, b"/image preview 1".to_vec())
                .unwrap();
            let preview = image::preview(&runtime, &cli.attachments[0], 2, 2).unwrap();
            let mut color = Vec::new();
            write_cli_image_preview(&mut color, &preview, false).unwrap();
            let color = String::from_utf8(color).unwrap();
            assert!(color.contains("\x1b[38;2;") && color.contains('▀'));
            let mut grayscale = Vec::new();
            write_cli_image_preview(&mut grayscale, &preview, true).unwrap();
            assert!(!grayscale.contains(&0x1b));
            assert_eq!(cli_image_pixel(&preview, 0, 1), [192, 192, 192]);
            cli.line_action(&mut runtime, b"/image transform 1 --crop 9 0 1 1".to_vec())
                .unwrap();
            assert_eq!(cli.attachments, before.attachments);
            assert_eq!(cli.composer_version, before.version);

            let connection = rusqlite::Connection::open(root.0.join("runtime.db")).unwrap();
            if unknown {
                connection.execute_batch(
                    "CREATE TABLE image_parent(id INTEGER PRIMARY KEY);
                     CREATE TABLE image_child(id INTEGER REFERENCES image_parent(id) DEFERRABLE INITIALLY DEFERRED);
                     CREATE TRIGGER image_save_failure AFTER UPDATE ON session_input_drafts
                     BEGIN INSERT INTO image_child VALUES (1); END;"
                ).unwrap();
            } else {
                connection
                    .execute_batch(
                        "CREATE TRIGGER image_save_failure BEFORE UPDATE ON session_input_drafts
                     BEGIN SELECT RAISE(ABORT, 'forced image save failure'); END;",
                    )
                    .unwrap();
            }
            cli.line_action(
                &mut runtime,
                b"/image transform 1 --crop 1 0 1 2 --fit 1 1".to_vec(),
            )
            .unwrap();
            let candidate = cli.attachments.clone();
            assert_ne!(candidate[0], before.attachments[0]);
            assert_eq!(candidate[1], before.attachments[1]);
            assert!(matches!(
                cli.composer_autosave.status(),
                ComposerAutosaveStatus::Pending { .. }
            ));
            cli.save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
                .unwrap();
            assert!(matches!(
                cli.composer_autosave.status(),
                ComposerAutosaveStatus::Failed { outcome_unknown, .. } if outcome_unknown == unknown
            ));
            assert_eq!(cli.attachments, candidate);
            assert_eq!(runtime.input_draft().unwrap(), Some(before));
            connection
                .execute_batch("DROP TRIGGER image_save_failure;")
                .unwrap();
            cli.save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(10))
                .unwrap();
            assert_eq!(cli.attachments, candidate);
            cli.line_action(&mut runtime, b"/draft save".to_vec())
                .unwrap();
            assert_eq!(
                runtime.input_draft().unwrap().unwrap().attachments,
                candidate
            );
            drop(connection);
            drop(cli);
            drop(runtime);

            std::fs::remove_file(root.0.join("image.png")).unwrap();
            let mut runtime = reopen_image_test_runtime(&root.0, session_id.clone());
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
            cli.interactive = true;
            cli.restore_input_draft(&runtime).unwrap();
            assert_eq!(cli.attachments, candidate);
            cli.line_action(&mut runtime, b"/image preview 1".to_vec())
                .unwrap();
            cli.line_action(&mut runtime, b"/image reset 1".to_vec())
                .unwrap();
            let (result, origin) = cli.attachments[0].fixed_image_source().unwrap();
            assert!(origin.transform.is_none());
            assert_eq!(runtime.read_managed_blob(result).unwrap(), png);
            let reset = cli.attachments.clone();
            cli.save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
                .unwrap();
            drop(cli);
            drop(runtime);
            let reopened = reopen_image_test_runtime(&root.0, session_id);
            assert_eq!(reopened.input_draft().unwrap().unwrap().attachments, reset);
        }
    }

    #[test]
    fn image_commands_edit_and_reopen_recovery_without_changing_composer() {
        let (root, mut runtime) = idle_runtime("image-recovery-edit");
        let root = ReviewTestRoot(root);
        let png = image_test_png();
        std::fs::write(root.0.join("image.png"), &png).unwrap();
        runtime
            .save_input_draft("ordinary draft".to_owned(), Vec::new())
            .unwrap();
        let ordinary = runtime.input_draft().unwrap().unwrap();
        let selections = vec![
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("image.png").unwrap()),
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("missing.txt").unwrap()),
        ];
        let crate::session::EnqueueInputOutcome::Recovered(recovered, _) = runtime
            .enqueue_interactive_follow_up("recover me".to_owned(), selections, false, None)
            .unwrap()
        else {
            panic!("the missing file should produce a recovery item");
        };
        let session_id = runtime.projection().session_id().clone();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.restore_input_draft(&runtime).unwrap();
        cli.line_action(
            &mut runtime,
            format!("/draft edit {}", recovered.recovery_id).into_bytes(),
        )
        .unwrap();
        let edit_before = cli.recovery_edit.clone().unwrap();
        cli.line_action(&mut runtime, b"/image preview 1".to_vec())
            .unwrap();
        assert_eq!(cli.recovery_edit.as_ref(), Some(&edit_before));
        cli.line_action(&mut runtime, b"/image transform 1 --crop 0 0 1 2".to_vec())
            .unwrap();
        let edit = cli.recovery_edit.clone().unwrap();
        assert_eq!(edit.edit_version, edit_before.edit_version + 1);
        assert_eq!(edit.attachments[1], edit_before.attachments[1]);
        assert!(edit.attachments[0].fixed_image_source().is_some());
        cli.save_recovery_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
            .unwrap();
        assert_eq!(runtime.recovery_edit().unwrap(), Some(edit.clone()));
        assert_eq!(runtime.input_draft().unwrap(), Some(ordinary.clone()));
        drop(cli);
        drop(runtime);

        std::fs::remove_file(root.0.join("image.png")).unwrap();
        let mut runtime = reopen_image_test_runtime(&root.0, session_id.clone());
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.restore_input_draft(&runtime).unwrap();
        assert_eq!(cli.recovery_edit.as_ref(), Some(&edit));
        cli.line_action(&mut runtime, b"/image reset 1".to_vec())
            .unwrap();
        let reset = cli.recovery_edit.clone().unwrap();
        let (result, origin) = reset.attachments[0].fixed_image_source().unwrap();
        assert!(origin.transform.is_none());
        assert_eq!(runtime.read_managed_blob(result).unwrap(), png);
        cli.save_recovery_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
            .unwrap();
        drop(cli);
        drop(runtime);
        let reopened = reopen_image_test_runtime(&root.0, session_id);
        assert_eq!(reopened.recovery_edit().unwrap(), Some(reset));
        assert_eq!(reopened.input_draft().unwrap(), Some(ordinary));
    }

    #[test]
    fn attachment_list_previews_mixed_selections_without_capture() {
        use crate::input::MaterialRange;
        use crate::session::MaterialSaveOutcome;
        use codepursuit_core::CasSensitivity;
        use codepursuit_storage::MutationBlobInput;

        let (root, mut runtime) = idle_runtime("attachment-list-mixed");
        let whole = b"whole file before capture\n";
        let image = b"\x89PNG\r\n\x1a\nraw image bytes";
        std::fs::write(root.join("whole.txt"), whole).unwrap();
        std::fs::write(root.join("lines.txt"), b"one\ntwo\n").unwrap();
        std::fs::write(root.join("image.data"), image).unwrap();
        std::fs::write(
            root.join("large.txt"),
            vec![b'x'; MAX_CONTEXT_FRAGMENT_BYTES + 1],
        )
        .unwrap();
        let MaterialSaveOutcome::Saved(material) = runtime
            .create_input_material("original material\n")
            .unwrap()
        else {
            panic!("material must be saved");
        };
        let MaterialSaveOutcome::Saved(captured) =
            runtime.create_input_material("captured\n").unwrap()
        else {
            panic!("captured material must be saved");
        };
        let line_path = InputAttachmentPath::new("lines.txt").unwrap();
        let range = InputAttachmentLineRange::new(1, 1).unwrap();
        let preview =
            preview_attachment_lines(runtime.workspace_handle().as_ref(), &line_path, range)
                .unwrap();
        let mut selections = vec![
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("whole.txt").unwrap()),
            InputAttachmentSelection::lines(line_path, range, preview.digest.clone()),
        ];
        runtime
            .select_input_material(
                &material.material_id,
                Some(MaterialRange::Bytes { start: 0, end: 8 }),
                &mut selections,
            )
            .unwrap();
        let captured_attachment = codepursuit_core::InputAttachment::new(
            InputAttachmentPath::material(&material.material_id, 2).unwrap(),
            captured.source_blob.clone(),
        )
        .unwrap();
        selections.push(InputAttachmentSelection::from_accepted(&captured_attachment).unwrap());
        for path in ["image.data", "missing.txt", "large.txt"] {
            selections.push(InputAttachmentSelection::whole_file(
                InputAttachmentPath::new(path).unwrap(),
            ));
        }
        let whole_blob =
            MutationBlobInput::new(whole.to_vec(), "text/plain", CasSensitivity::Workspace)
                .unwrap();
        let image_blob =
            MutationBlobInput::new(image.to_vec(), "image/png", CasSensitivity::Workspace).unwrap();
        assert!(runtime.read_managed_blob(&whole_blob.reference()).is_err());
        assert!(runtime.read_managed_blob(&image_blob.reference()).is_err());
        let cursor = runtime.cursor();
        let version = runtime.input_draft_version().unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.attachments = selections.clone();
        assert!(matches!(
            cli.line_action(&mut runtime, b"/attach\n".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(cli.attachments, selections);
        drop(cli);
        assert_eq!(runtime.cursor(), cursor);
        assert_eq!(runtime.input_draft_version().unwrap(), version);
        assert!(runtime.projection().current_turn().is_none());
        assert!(runtime.follow_up_queue().unwrap().is_empty());
        assert!(runtime.read_managed_blob(&whole_blob.reference()).is_err());
        assert!(runtime.read_managed_blob(&image_blob.reference()).is_err());

        let diagnostics = String::from_utf8(diagnostics).unwrap();
        let labels = [
            "1. whole.txt".to_owned(),
            "2. lines.txt [L1-L1]".to_owned(),
            format!("3. material:{}#1 [bytes 0..8]", material.material_id),
            format!("4. material:{}#2", material.material_id),
            "5. image.data".to_owned(),
            "6. missing.txt".to_owned(),
            "7. large.txt".to_owned(),
        ];
        let mut offset = 0;
        for label in labels {
            let position = diagnostics[offset..].find(&label).expect(&diagnostics);
            offset += position + label.len();
        }
        assert!(
            diagnostics.contains("[captured bytes 0..9]"),
            "{diagnostics}"
        );
        assert!(diagnostics.contains("Saved material source · 8 selected bytes · text/plain"));
        assert!(diagnostics.contains(&material.source_blob.digest().to_lower_hex()));
        assert!(diagnostics.contains(&captured.source_blob.digest().to_lower_hex()));
        assert!(diagnostics.contains("Original preview SHA256:"));
        assert!(diagnostics.contains(&preview.digest.to_lower_hex()));
        assert!(diagnostics.contains("image/png"));
        assert!(
            diagnostics.contains("Image: original bytes, no conversion · Model images: unknown")
        );
        assert!(diagnostics.contains("Encoded image size: unknown"));
        assert!(diagnostics.contains("Image tokens: unknown"));
        assert!(diagnostics.contains("Current preview unavailable:"));
        assert!(diagnostics.contains("Text exceeds the 65536-byte attachment capture limit."));
        assert!(diagnostics.contains("Preview SHA256:"));
        assert!(diagnostics.contains("Captured on send or queue."));
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn attachment_list_shows_current_encoded_image_size_without_capture() {
        use codepursuit_core::CasSensitivity;
        use codepursuit_storage::MutationBlobInput;

        const FIRST: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99,
            0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        const SECOND: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0xf4, 0x22, 0x7f, 0x8a, 0x00, 0x00, 0x00, 0x0e, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x84, 0x01, 0x11, 0xf7, 0x03, 0xfd, 0xe3,
            0xc5, 0xf5, 0xef, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60,
            0x82,
        ];

        let (root, mut runtime) = idle_runtime("attachment-list-image-size");
        let image_path = root.join("image.png");
        std::fs::write(&image_path, FIRST).unwrap();
        let first =
            MutationBlobInput::new(FIRST.to_vec(), "image/png", CasSensitivity::Workspace).unwrap();
        let second =
            MutationBlobInput::new(SECOND.to_vec(), "image/png", CasSensitivity::Workspace)
                .unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.line_action(&mut runtime, b"/attach image.png\n".to_vec())
            .unwrap();
        let selections = cli.attachments.clone();
        assert_eq!(selections.len(), 1);
        let composer_version = cli.composer_version;
        let draft_version = runtime.input_draft_version().unwrap();
        let cursor = runtime.cursor();
        let ledger_entries = runtime.product_view().ledger_entries;

        cli.line_action(&mut runtime, b"/attach\n".to_vec())
            .unwrap();
        std::fs::write(&image_path, SECOND).unwrap();
        cli.line_action(&mut runtime, b"/attach\n".to_vec())
            .unwrap();

        assert_eq!(cli.attachments, selections);
        assert_eq!(cli.composer_version, composer_version);
        drop(cli);
        assert_eq!(runtime.input_draft_version().unwrap(), draft_version);
        assert_eq!(runtime.cursor(), cursor);
        assert_eq!(runtime.product_view().ledger_entries, ledger_entries);
        assert!(runtime.projection().current_turn().is_none());
        assert!(runtime.follow_up_queue().unwrap().is_empty());
        assert!(runtime.read_managed_blob(&first.reference()).is_err());
        assert!(runtime.read_managed_blob(&second.reference()).is_err());

        let diagnostics = String::from_utf8(diagnostics).unwrap();
        let first_size = diagnostics.find("Encoded image size: 1×1 px").unwrap();
        let second_size = diagnostics.find("Encoded image size: 2×1 px").unwrap();
        assert!(first_size < second_size, "{diagnostics}");
        assert!(diagnostics.contains(&first.reference().digest().to_lower_hex()));
        assert!(diagnostics.contains(&second.reference().digest().to_lower_hex()));
        assert_eq!(diagnostics.matches("Image tokens: unknown").count(), 2);
        assert_eq!(
            diagnostics
                .matches("Image: original bytes, no conversion · Model images: unknown")
                .count(),
            2
        );
        assert_eq!(diagnostics.matches("Captured on send or queue.").count(), 2);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn attachment_list_keeps_line_binding_and_whole_file_is_captured_at_send() {
        let (root, mut runtime) = idle_runtime("attachment-list-drift");
        std::fs::write(root.join("whole.txt"), b"old whole\n").unwrap();
        std::fs::write(root.join("lines.txt"), b"old line\nsecond\n").unwrap();
        let path = InputAttachmentPath::new("lines.txt").unwrap();
        let range = InputAttachmentLineRange::new(1, 1).unwrap();
        let preview =
            preview_attachment_lines(runtime.workspace_handle().as_ref(), &path, range).unwrap();
        let line_selection = InputAttachmentSelection::lines(path, range, preview.digest.clone());
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.attachments = vec![
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("whole.txt").unwrap()),
            line_selection.clone(),
        ];
        let version = cli.composer_version;
        let cursor = runtime.cursor();
        cli.line_action(&mut runtime, b"/attach\n".to_vec())
            .unwrap();
        std::fs::write(root.join("whole.txt"), b"new whole\n").unwrap();
        std::fs::write(root.join("lines.txt"), b"new line\nsecond\n").unwrap();
        cli.line_action(&mut runtime, b"/attach\n".to_vec())
            .unwrap();
        assert_eq!(cli.attachments[1], line_selection);
        assert_eq!(cli.composer_version, version);
        assert_eq!(runtime.cursor(), cursor);
        let failure = runtime.start_turn_step(
            CommandId::new("attachment-list-stale-command").unwrap(),
            TurnId::new("attachment-list-stale-turn").unwrap(),
            "send".to_owned(),
            cli.attachments.clone(),
        );
        assert!(failure.is_err());
        assert!(
            failure
                .err()
                .unwrap()
                .to_string()
                .contains("selected lines changed since preview")
        );
        assert_eq!(runtime.cursor(), cursor);
        assert!(runtime.projection().current_turn().is_none());
        cli.line_action(&mut runtime, b"/detach lines.txt\n".to_vec())
            .unwrap();
        let attachments = cli.attachments.clone();
        drop(cli);
        let codepursuit_core::RuntimeStep::ProviderDispatch { request, .. } = runtime
            .start_turn_step(
                CommandId::new("attachment-list-send-command").unwrap(),
                TurnId::new("attachment-list-send-turn").unwrap(),
                "send".to_owned(),
                attachments,
            )
            .unwrap()
        else {
            panic!("the current whole file should be captured for sending");
        };
        let context = match request {
            codepursuit_core::ProviderRequest::Start { context, .. }
            | codepursuit_core::ProviderRequest::Continue { context, .. } => context,
            codepursuit_core::ProviderRequest::NativeContinuation { .. } => {
                panic!("expected a compiled context request")
            }
        };
        let captured = context
            .fragments()
            .iter()
            .find_map(|fragment| match fragment.content() {
                codepursuit_core::ContextFragmentContent::UserInput { attachments, .. } => {
                    Some(attachments)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].bytes(), b"new whole\n");
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(diagnostics.contains("matches original preview"));
        assert!(diagnostics.contains("STALE: selected lines changed"));
        assert!(diagnostics.contains(&preview.digest.to_lower_hex()));
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn material_list_labels_captured_and_retained_source_ranges() {
        use crate::input::MaterialRange;
        use crate::session::{MaterialDeleteOutcome, MaterialSaveOutcome};

        let (root, mut runtime) = idle_runtime("material-list-source-labels");
        let MaterialSaveOutcome::Saved(material) =
            runtime.create_input_material("first\nsecond\n").unwrap()
        else {
            panic!("material must be saved");
        };
        let MaterialSaveOutcome::Saved(captured_source) =
            runtime.create_input_material("second\n").unwrap()
        else {
            panic!("captured source must be saved");
        };
        let mut selections = Vec::new();
        runtime
            .select_input_material(
                &material.material_id,
                Some(MaterialRange::Bytes { start: 0, end: 6 }),
                &mut selections,
            )
            .unwrap();
        let captured = codepursuit_core::InputAttachment::new(
            InputAttachmentPath::material(&material.material_id, 2).unwrap(),
            captured_source.source_blob,
        )
        .unwrap();
        selections.push(InputAttachmentSelection::from_accepted(&captured).unwrap());
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.input_draft_loaded = true;
        cli.attachments = selections;
        cli.line_action(&mut runtime, b"/material\n".to_vec())
            .unwrap();

        let snapshot = InteractiveInputSnapshot {
            composer: SessionInputDraft {
                version: 1,
                input: String::new(),
                attachments: Vec::new(),
            },
            recovery_edit: None,
            unsubmitted: None,
        };
        assert_eq!(
            runtime
                .delete_input_material(&material.material_id, &snapshot)
                .unwrap(),
            MaterialDeleteOutcome::Deleted
        );
        cli.line_action(&mut runtime, b"/material\n".to_vec())
            .unwrap();
        let absent_blob = codepursuit_storage::MutationBlobInput::new(
            b"unpublished material source".to_vec(),
            "text/plain",
            codepursuit_core::CasSensitivity::Workspace,
        )
        .unwrap();
        cli.attachments.push(
            InputAttachmentSelection::material(
                InputAttachmentPath::material(&material.material_id, 3).unwrap(),
                absent_blob.reference().clone(),
                0..1,
            )
            .unwrap(),
        );
        cli.line_action(
            &mut runtime,
            format!("/material unselect {} 3\n", material.material_id).into_bytes(),
        )
        .unwrap();
        assert_eq!(cli.attachments.len(), 2);
        drop(cli);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        let (before, after) = diagnostics.rsplit_once("Materials:").unwrap();
        assert!(before.contains("#1 material:") && before.contains("[bytes 0..6]"));
        assert!(before.contains("#2 material:") && before.contains("[captured bytes 0..7]"));
        assert!(after.contains("#1 material:") && after.contains("[source bytes 0..6]"));
        assert!(after.contains("#2 material:") && after.contains("[source bytes 0..7]"));
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unsubmitted_material_replacement_saves_its_version_without_changing_composer() {
        use crate::input::MaterialRange;
        use crate::session::{EnqueueInputOutcome, MaterialSaveOutcome};

        let (root, mut runtime) = idle_runtime("unsubmitted-material-replace");
        let MaterialSaveOutcome::Saved(material) = runtime.create_input_material("A\nB\n").unwrap()
        else {
            panic!("material must be saved");
        };
        let mut selections = Vec::new();
        runtime
            .select_input_material(
                &material.material_id,
                Some(MaterialRange::Bytes { start: 0, end: 2 }),
                &mut selections,
            )
            .unwrap();
        let composer = SessionInputDraft {
            version: 1,
            input: "original composer".to_owned(),
            attachments: vec![InputAttachmentSelection::whole_file(
                InputAttachmentPath::new("original.txt").unwrap(),
            )],
        };
        runtime.save_composer_draft(&composer).unwrap();
        let missing =
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("missing.txt").unwrap());
        for index in 0..codepursuit_storage::MAX_RECOVERED_INPUTS {
            assert!(matches!(
                runtime
                    .enqueue_interactive_follow_up(
                        format!("rejected {index}"),
                        vec![missing.clone()],
                        false,
                        None,
                    )
                    .unwrap(),
                EnqueueInputOutcome::Recovered(_, _)
            ));
        }
        let EnqueueInputOutcome::NotReserved(candidate) = runtime
            .enqueue_interactive_follow_up("unsubmitted".to_owned(), selections, false, None)
            .unwrap()
        else {
            panic!("full recovery capacity must retain the unsubmitted input");
        };
        let first = runtime.recovered_inputs()[0].clone();
        runtime
            .delete_recovered_input(&first.recovery_id, first.version)
            .unwrap();
        let candidate_id = candidate.recovery_id.clone();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.input_draft_loaded = true;
        cli.composer_version = composer.version;
        cli.rejected_input = Some(composer.input.clone());
        cli.attachments = composer.attachments.clone();
        cli.unsubmitted = Some(candidate);
        let unsubmitted = cli.unsubmitted.clone();
        let cursor = runtime.cursor();
        cli.line_action(&mut runtime, b"/attach\n".to_vec())
            .unwrap();
        assert_eq!(cli.unsubmitted, unsubmitted);
        assert_eq!(cli.composer_version, composer.version);
        assert_eq!(runtime.cursor(), cursor);
        cli.line_action(
            &mut runtime,
            format!("/material replace {} 1 bytes:2:4\n", material.material_id).into_bytes(),
        )
        .unwrap();
        let changed = cli.unsubmitted.as_ref().unwrap();
        assert_eq!(changed.version, 1);
        assert_eq!(changed.attachments[0].material_source().unwrap().1, 2..4);
        assert_eq!(
            cli.composer_autosave_snapshot(cli.composer_version),
            composer
        );
        cli.line_action(&mut runtime, b"/draft save\n".to_vec())
            .unwrap();
        assert!(cli.unsubmitted.is_none());
        let journal = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
            root.join("runtime.db"),
            runtime.projection().session_id().clone(),
        )
        .unwrap();
        let saved = journal.recovered_input(&candidate_id).unwrap().unwrap();
        assert_eq!(saved.version, 1);
        assert_eq!(saved.attachments[0].material_source().unwrap().1, 2..4);
        assert_eq!(journal.input_draft().unwrap().unwrap(), composer);
        drop(journal);
        drop(cli);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(diagnostics.contains(&format!(
            "1. material:{}#1 [bytes 0..2]",
            material.material_id
        )));
        assert!(!diagnostics.contains("original.txt"));
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn partial_cli_adapter_reads_locally_and_submits_a_new_reference_only_input() {
        let (root, mut runtime) = idle_runtime("partial-cli-adapter");
        let (attempt, item) = partial::seed_test_observation(&mut runtime);
        let before = runtime.cursor();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        assert!(matches!(
            cli.line_action(&mut runtime, b"/partial list\n".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert!(matches!(
            cli.line_action(
                &mut runtime,
                format!("/partial show {} {}\n", attempt.as_str(), item.as_str()).into_bytes()
            )
            .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(
            runtime.cursor(),
            before,
            "listing and reading are local queries"
        );
        let action = cli
            .line_action(
                &mut runtime,
                format!("/partial continue {} focus on tests\n", attempt.as_str()).into_bytes(),
            )
            .unwrap();
        let OwnerAction::InteractiveCommand {
            command: RuntimeCommand::StartTurn { input, .. },
            ..
        } = action
        else {
            panic!("explicit continuation must enter normal interactive input admission");
        };
        assert!(input.contains(attempt.as_str()));
        assert!(input.contains(item.as_str()));
        assert!(input.contains("provider.output.read"));
        assert!(input.contains("focus on tests"));
        assert!(!input.contains("retained text café"));
        drop(cli);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(
            diagnostics.contains("retained text café ✓"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("partial-test-source-turn"),
            "{diagnostics}"
        );
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn partial_cli_copies_json_quoted_newline_item_from_list_to_reader() {
        let (root, mut runtime) = idle_runtime("partial-newline-item");
        let (attempt, item) = partial::seed_test_observation_with_item(&mut runtime, "item\nid");
        let cursor = runtime.cursor();
        let listing = partial::list(&runtime.product_view());
        let attempt_token = listing
            .lines()
            .next()
            .unwrap()
            .split_once(" · attempt ")
            .unwrap()
            .1;
        let item_token = listing
            .lines()
            .find_map(|line| {
                line.strip_prefix("  item ")
                    .and_then(|line| line.split_once(" · ").map(|pair| pair.0))
            })
            .expect("the saved item is shown on one line");
        assert_eq!(item_token, r#""item\nid""#);
        let command = format!("/partial show {attempt_token} {item_token}\n");
        assert_eq!(
            partial::command(command.trim_end()),
            Some(Ok(partial::PartialCommand::Show {
                attempt_id: attempt,
                assistant_item_id: item,
                offset: 0,
            }))
        );
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        assert!(matches!(
            cli.line_action(&mut runtime, command.into_bytes()).unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(runtime.cursor(), cursor);
        drop(cli);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(
            diagnostics.contains("retained text café ✓"),
            "{diagnostics}"
        );
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn partial_cli_continue_respects_goal_unknown_usage_gate() {
        use codepursuit_core::{
            ModelAttemptOutcome, ProviderEvent, ProviderPort, ProviderRequest, ProviderTerminal,
            RuntimePortError, RuntimeStep, TurnTerminalState,
        };
        use codepursuit_storage::{GoalDispatchStart, GoalRequestScope, GoalStatus};

        #[derive(Default)]
        struct NoProviderDispatch {
            preparations: usize,
            requests: usize,
        }

        impl ProviderPort for NoProviderDispatch {
            fn send(&mut self, _: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
                self.requests += 1;
                Err(RuntimePortError::new("unexpected Provider dispatch"))
            }

            fn cancel(
                &mut self,
                _: &ModelAttemptId,
            ) -> Result<codepursuit_core::ProviderCancellationOutcome, RuntimePortError>
            {
                Ok(codepursuit_core::ProviderCancellationOutcome::LocalTransportAborted)
            }
        }

        impl CancellableProviderPort for NoProviderDispatch {
            type Cancellation = ProcessCancellation;

            fn prepare_dispatch(&mut self) -> Self::Cancellation {
                self.preparations += 1;
                ProcessCancellation::default()
            }

            fn set_tool_directory(
                &mut self,
                _: Vec<codepursuit_providers::ProviderToolDefinition>,
            ) -> Result<(), RuntimePortError> {
                Ok(())
            }
        }

        let (root, mut runtime) = idle_runtime("partial-goal-unknown-usage");
        let (source_attempt, source_item) = partial::seed_test_observation(&mut runtime);
        let source_turn = runtime.projection().current_turn().unwrap();
        assert_eq!(source_turn.terminal(), Some(TurnTerminalState::Failed));
        assert_eq!(
            source_turn.attempts()[0].outcome(),
            Some(ModelAttemptOutcome::OutcomeUnknown)
        );
        assert!(source_turn.attempts()[0].usage().is_empty());
        let source_record = runtime
            .provider_output_record(&source_attempt, &source_item)
            .unwrap();

        runtime.set_goal("finish the task", Some(100)).unwrap();
        let RuntimeStep::ProviderDispatch {
            attempt_id: metered_attempt,
            ..
        } = runtime
            .start_turn_step(
                CommandId::new("partial-goal-meter-start").unwrap(),
                TurnId::new("partial-goal-meter-turn").unwrap(),
                "a Goal request with no reported usage".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the Goal request must reach Provider admission");
        };
        let GoalDispatchStart::Allowed(ticket) = runtime
            .begin_goal_request(&metered_attempt, GoalRequestScope::ParentModel)
            .unwrap()
        else {
            panic!("the first budgeted Goal request must be admitted");
        };
        let session_id = runtime.projection().session_id().clone();
        let store = runtime.goal_store_handle();
        assert!(store.settle(&session_id, &ticket, None).unwrap());
        runtime
            .complete_provider_step(
                metered_attempt.clone(),
                Ok(vec![
                    ProviderEvent::TransportEnded {
                        attempt_id: metered_attempt.clone(),
                    },
                    ProviderEvent::Terminal {
                        attempt_id: metered_attempt,
                        terminal: ProviderTerminal::abnormal_eof(),
                    },
                ]),
            )
            .unwrap();
        let goal_before = runtime.goal().unwrap().unwrap();
        assert_eq!(goal_before.status, GoalStatus::Active);
        assert_eq!(goal_before.token_budget, Some(100));
        assert_eq!(goal_before.unknown_requests, 1);
        assert_eq!(goal_before.known_tokens, 0);
        let original_records = runtime.records().to_vec();

        let mut provider = NoProviderDispatch::default();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        let (sender, receiver) = mpsc::sync_channel(2);
        sender
            .send(OwnerEvent::Input(CliInput::Line(
                format!(
                    "/partial continue {} finish the task\n",
                    source_attempt.as_str()
                )
                .into_bytes(),
            )))
            .unwrap();
        sender.send(OwnerEvent::Eof).unwrap();
        serve_owner(&mut runtime, &mut provider, &mut cli, &sender, &receiver).unwrap();

        assert_eq!(provider.preparations, 0);
        assert_eq!(provider.requests, 0);
        let goal_after = runtime.goal().unwrap().unwrap();
        assert_eq!(goal_after.status, GoalStatus::UsageLimited);
        assert_eq!(goal_after.unknown_requests, 1);
        assert_eq!(goal_after.known_tokens, 0);
        assert_eq!(store.pending_count_for(&session_id).unwrap(), 0);
        let turn = runtime.projection().current_turn().unwrap();
        assert_eq!(turn.terminal(), Some(TurnTerminalState::Failed));
        let denied = turn.attempts().last().unwrap();
        assert!(
            denied
                .dispatch_not_started()
                .unwrap()
                .reason()
                .contains("unknown")
        );
        assert!(denied.usage().is_empty());
        assert!(runtime.product_view().items.iter().any(|item| matches!(
            &item.content, ProductViewContent::User { text, .. }
                if text.contains(source_attempt.as_str()) && text.contains(source_item.as_str())
                    && text.contains("provider.output.read") && !text.contains("retained text café")
        )));
        assert_eq!(
            &runtime.records()[..original_records.len()],
            original_records.as_slice()
        );
        assert_eq!(
            runtime
                .provider_output_record(&source_attempt, &source_item)
                .unwrap(),
            source_record
        );

        drop(cli);
        drop(store);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn status_shows_continuation_attempts_and_durable_usage() {
        let (root, runtime) = idle_runtime("continuation-status");
        let _root = ReviewTestRoot(root);
        let mut view = runtime.product_view();
        let attempt = |id, outcome, output_tokens| crate::AttemptView {
            actual_service_tier: None,
            actual_speed: None,
            attempt_id: ModelAttemptId::new(id).unwrap(),
            outcome: Some(outcome),
            terminal_cause: (outcome == ModelAttemptOutcomeView::Incomplete).then(|| {
                crate::ProviderTerminalCauseView::Incomplete {
                    reason: "continuation".to_owned(),
                }
            }),
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            dispatch_not_started: None,
            response_rejection: None,
            usage: vec![crate::ProviderUsageView {
                source: UsageSourceView::ProviderReported,
                finality: UsageFinalityView::Final,
                input_tokens: Some(3),
                output_tokens: Some(output_tokens),
                cache_creation_input_tokens: None,
                cached_input_tokens: None,
                reasoning_tokens: None,
                total_tokens: None,
            }],
            diagnostics: Vec::new(),
        };
        view.previous_provider_continuations = vec![
            attempt("hop-one", ModelAttemptOutcomeView::Incomplete, 20),
            attempt("hop-two", ModelAttemptOutcomeView::Completed, 5),
        ];
        view.current_attempt = Some(attempt("after-tool", ModelAttemptOutcomeView::Completed, 4));
        view.last_context = None;
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, view);
        cli.render_runtime_status(&runtime).unwrap();
        drop(cli);

        let text = String::from_utf8(diagnostics).unwrap();
        assert!(
            text.contains("previous continuation attempt=hop-one outcome=incomplete"),
            "{text}"
        );
        assert!(
            text.contains("previous continuation attempt=hop-two outcome=completed"),
            "{text}"
        );
        assert!(text.contains("cause=incomplete: continuation"), "{text}");
        for output_tokens in [20, 5, 4] {
            assert!(
                text.contains(&format!("output_tokens={output_tokens}")),
                "{text}"
            );
        }
        drop(runtime);
    }

    #[test]
    fn status_labels_context_estimate_source_and_empty_usage() {
        let (root, runtime) = idle_runtime("context-estimate-source");
        let _root = ReviewTestRoot(root);
        for (source, expected) in [
            (
                Some("local_request_heuristic"),
                "estimate_source=Local request heuristic estimate_error=uncalibrated",
            ),
            (
                Some("provider_input_plus_delta"),
                "estimate_source=Measured input + estimated additions estimate_error=+5 tokens (+25.0%)",
            ),
            (None, "estimate_source=unknown estimate_error=unknown"),
        ] {
            let mut view = runtime.product_view();
            view.last_context = Some(crate::ContextWindowView {
                attempt_id: ModelAttemptId::new("estimate-attempt").unwrap(),
                kind: ContextDispatchKindView::Turn,
                active: true,
                compiled_bytes: 100,
                image_bytes: 0,
                budget_bytes: 200,
                budget_assessment: Some(crate::ContextBudgetAssessmentView {
                    context_window_tokens: Some(120),
                    request_bytes: Some(125),
                    transport_limit_bytes: Some(1000),
                    image_limit_bytes: codepursuit_core::MAX_CONTEXT_IMAGE_BYTES,
                    text_item_limit_bytes: codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES,
                    replay_limit_bytes: codepursuit_core::MAX_RESPONSE_REPLAY_BYTES,
                    assistant_text_bytes: Some(11),
                    replay_bytes: Some(81),
                    local_estimate_tokens: Some(25),
                    measured_prefix_tokens: (source == Some("provider_input_plus_delta"))
                        .then_some(21),
                    comparable_input_tokens: (source == Some("provider_input_plus_delta"))
                        .then_some(20),
                    estimated_tokens: 25,
                    estimate_source: source.map(str::to_owned),
                    input_ceiling: Some(100),
                    input_threshold: Some(90),
                    output_reserve: Some(10),
                    reserve_source: "request_cap".to_owned(),
                    limit_source: None,
                    opaque_proxy_tokens: 0,
                    images_unestimated: false,
                }),
                usage: Vec::new(),
            });
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut cli = adapter(&mut output, &mut diagnostics, view);
            cli.render_runtime_status(&runtime).unwrap();
            drop(cli);
            let text = String::from_utf8(diagnostics).unwrap();
            assert!(text.contains(expected), "{text}");
            assert!(text.contains("output_reserve=10 (request_cap)"), "{text}");
            assert!(text.contains("window_tokens=120"), "{text}");
            assert!(
                text.contains("request_bytes=125 transport_limit_bytes=1000"),
                "{text}"
            );
            assert!(
                text.contains("assistant_text_bytes=11 response_replay_bytes=81"),
                "{text}"
            );
            assert!(
                text.contains("latest_request_usage no usage recorded"),
                "{text}"
            );
        }
    }

    #[test]
    fn response_capacity_status_separates_failed_turn_and_completed_request() {
        let (root, runtime) = idle_runtime("response-capacity-status");
        let _root = ReviewTestRoot(root);
        let mut view = runtime.product_view();
        view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: TurnId::new("capacity-turn").unwrap(),
            state: SnapshotTurnState::Failed,
            pending_approvals: Vec::new(),
            pending_interaction: None,
        });
        view.current_attempt = Some(crate::AttemptView {
            actual_service_tier: None,
            actual_speed: None,
            attempt_id: ModelAttemptId::new("capacity-attempt").unwrap(),
            outcome: Some(ModelAttemptOutcomeView::Completed),
            terminal_cause: None,
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            dispatch_not_started: None,
            response_rejection: Some(
                codepursuit_core::ResponseRejection::ReplayCapacityExceeded {
                    actual_bytes: 262_699,
                    limit_bytes: 262_144,
                },
            ),
            usage: vec![crate::ProviderUsageView {
                source: UsageSourceView::ProviderReported,
                finality: UsageFinalityView::Final,
                input_tokens: Some(20),
                output_tokens: Some(30_000),
                cache_creation_input_tokens: None,
                cached_input_tokens: None,
                reasoning_tokens: None,
                total_tokens: Some(30_020),
            }],
            diagnostics: Vec::new(),
        });
        // Reopened Sessions have the durable attempt without in-memory context.
        view.last_context = None;
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, view);
        cli.render_runtime_status(&runtime).unwrap();
        drop(cli);

        let text = String::from_utf8(diagnostics).unwrap();
        assert!(text.contains("turn=failed"), "{text}");
        assert!(
            text.contains("attempt=capacity-attempt outcome=completed"),
            "{text}"
        );
        assert!(
            text.contains("Local response replay capacity exceeded"),
            "{text}"
        );
        assert!(text.contains("262699 bytes (limit 262144 bytes"), "{text}");
        assert!(
            text.contains("public response text plus native carrier"),
            "{text}"
        );
        assert!(text.contains("send a new message"), "{text}");
        assert!(text.contains("not executed"), "{text}");
        assert!(
            text.contains("source=provider-reported finality=final"),
            "{text}"
        );
        assert!(
            text.contains("input_tokens=20 output_tokens=30000 total_tokens=30020"),
            "{text}"
        );
        assert!(!text.contains("outcome_unknown"), "{text}");
        assert!(output.is_empty());
        drop(runtime);
    }

    #[test]
    fn not_sent_status_preserves_failed_turn_and_never_calls_attempt_active() {
        let (root, runtime) = idle_runtime("not-sent-status");
        let _root = ReviewTestRoot(root);
        let mut view = runtime.product_view();
        view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: TurnId::new("not-sent-turn").unwrap(),
            state: SnapshotTurnState::Failed,
            pending_approvals: Vec::new(),
            pending_interaction: None,
        });
        view.current_attempt = Some(crate::AttemptView {
            actual_service_tier: None,
            actual_speed: None,
            attempt_id: ModelAttemptId::new("not-sent-attempt").unwrap(),
            outcome: None,
            terminal_cause: None,
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            response_rejection: None,
            dispatch_not_started: Some(crate::view::DispatchNotStartedView {
                reason: "budget exhausted".to_owned(),
                truncated: true,
            }),
            usage: Vec::new(),
            diagnostics: Vec::new(),
        });
        view.last_context = None;
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, view);
        cli.exit = Some(RunExit::Failed);
        assert!(matches!(
            cli.finish_or_prompt(&runtime).unwrap(),
            OwnerControl::Exit
        ));
        drop(cli);
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(text.contains("turn=failed"), "{text}");
        assert!(
            text.contains("Not sent: budget exhausted (reason truncated)"),
            "{text}"
        );
        assert!(text.contains("send a new message"), "{text}");
        assert!(!text.contains("outcome=active"), "{text}");
        assert!(output.is_empty());
    }

    #[test]
    fn task_output_keeps_the_gap_and_page_command_on_the_selected_stream() {
        let head = b"err\x1b[31m";
        let tail = b"end";
        let render = |offset, live| {
            let page = codepursuit_storage::page_retained_background_output(
                head, tail, 32, offset, 128, live,
            )
            .unwrap();
            let mut text = Vec::new();
            render_task_output_page(&mut text, &page, ToolOutputStream::Stderr, "task-a-1")
                .unwrap();
            String::from_utf8(text).unwrap()
        };
        let first = render(0, true);
        assert!(first.contains("stderr · bytes 0..8 of 43 total"), "{first}");
        assert!(first.contains("11 bytes retained · bytes 8..40 unavailable"));
        assert!(!first.contains('\x1b'));
        assert!(first.contains("Next: /tasks output task-a-1 stderr 40"));
        let last = render(40, false);
        assert!(last.contains("stderr · bytes 40..43 of 43 total"), "{last}");
        assert!(last.ends_with("end\n"));
    }

    #[test]
    fn task_stop_requires_exactly_one_id() {
        let (root, mut runtime) = idle_runtime("task-stop-usage");
        let _root = ReviewTestRoot(root);
        for command in ["/tasks stop", "/tasks stop task-1 task-2"] {
            let (mut output, mut diagnostics) = (Vec::new(), Vec::new());
            let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
            cli.tasks_action(&mut runtime, command).unwrap();
            assert_eq!(
                String::from_utf8(diagnostics).unwrap().trim(),
                "Usage: /tasks stop TASK_ID"
            );
        }
    }

    #[test]
    fn tasks_list_keeps_each_process_command_and_its_cwd_distinct() {
        let (root, mut runtime) = idle_runtime("tasks-list-cwd");
        let root = ReviewTestRoot(root);
        std::fs::create_dir(root.0.join("check area")).unwrap();
        let workspace = runtime.workspace_handle();
        let planner = crate::tools::BuiltinToolPlanner::new(workspace.as_ref());
        let turn = TurnId::new("tasks-turn").unwrap();
        let attempt = ModelAttemptId::new("tasks-attempt").unwrap();
        let (mut output, mut diagnostics) = (Vec::new(), Vec::new());
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        for (operation, command, cwd) in [
            (PROCESS_RUN_OPERATION, "pwd", None),
            (VERIFICATION_RUN_OPERATION, "check", Some("check area")),
        ] {
            let intent = planner
                .plan_intent(
                    &attempt,
                    ToolCallId::new(command).unwrap(),
                    operation,
                    &serde_json::json!({"argv":[command], "background":true, "cwd":cwd})
                        .to_string(),
                )
                .unwrap();
            runtime
                .prepare_background_process_task(
                    &turn,
                    &attempt,
                    &intent,
                    intent.effects()[0].effect_id(),
                )
                .unwrap()
                .unwrap();
        }
        cli.tasks_action(&mut runtime, "/tasks").unwrap();
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(
            text.lines()
                .any(|line| line.ends_with("command=pwd  cwd=.")),
            "{text}"
        );
        assert!(
            text.lines()
                .any(|line| line.ends_with("command=check  cwd=check area")),
            "{text}"
        );
        drop(runtime);
    }

    fn seed_cli_coding_task(
        root: &std::path::Path,
        runtime: &SessionRuntime,
        task_id: &str,
        child_id: &str,
        effort: Option<&str>,
    ) -> (
        codepursuit_storage::SqliteRuntimeJournal,
        codepursuit_storage::BackgroundCodingRootSpec,
    ) {
        use codepursuit_storage::{
            BackgroundCodingMaterializationPolicy, BackgroundCodingObjectFormat,
            BackgroundCodingRootSpec, BackgroundCodingTaskSpec, SqliteRuntimeJournal,
        };

        let database = root.join("runtime.db");
        let child = SessionId::new(child_id).unwrap();
        let workspace_id = WorkspaceId::new(format!("{child_id}-workspace")).unwrap();
        let allocation =
            crate::coding_workspace::allocate_coding_workspace(&database, &child, &workspace_id)
                .unwrap();
        let root_spec = BackgroundCodingRootSpec {
            child_session_id: child_id.to_owned(),
            root_owner_task_id: task_id.to_owned(),
            base_commit: "a".repeat(40),
            object_format: BackgroundCodingObjectFormat::Sha1,
            materialization_policy: BackgroundCodingMaterializationPolicy {
                autocrlf: "false".to_owned(),
                eol: "lf".to_owned(),
                safecrlf: "false".to_owned(),
                check_roundtrip_encoding: "SHIFT-JIS".to_owned(),
            },
            owner_container_path: allocation.container_path.to_str().unwrap().to_owned(),
            owner_container_identity: allocation.container_identity.clone(),
            workspace_id: workspace_id.as_str().to_owned(),
            root_identity: allocation.root_identity.clone(),
        };
        let task = BackgroundCodingTaskSpec {
            task_id: task_id.to_owned(),
            child_session_id: child_id.to_owned(),
            turn_id: format!("{task_id}-turn"),
            attempt_id: format!("{task_id}-attempt"),
            tool_call_id: format!("{task_id}-call"),
            effect_id: format!("{task_id}-effect"),
            intent_digest: format!("{task_id}-digest"),
            task: "implement the original task".to_owned(),
            acceptance: "check the result".to_owned(),
            model: "original-model".to_owned(),
            effort: effort.map(str::to_owned),
            child_turn_id: format!("{task_id}-child-turn"),
            start_command_id: format!("{task_id}-start"),
            deadline_at_milliseconds: i64::MAX,
        };
        let mut journal =
            SqliteRuntimeJournal::open(database, runtime.projection().session_id().clone())
                .unwrap();
        journal
            .prepare_background_coding_task(&root_spec, &task)
            .unwrap();
        (journal, root_spec)
    }

    fn settle_cli_coding_task(
        root: &std::path::Path,
        journal: &mut codepursuit_storage::SqliteRuntimeJournal,
        spec: &codepursuit_storage::BackgroundCodingRootSpec,
        terminal: serde_json::Value,
    ) {
        use codepursuit_storage::{BackgroundCodingSetupPhase, BackgroundCodingTaskState};

        let task_id = &spec.root_owner_task_id;
        journal
            .advance_background_coding_root(task_id, BackgroundCodingSetupPhase::Prepared)
            .unwrap();
        drop(
            crate::coding_workspace::publish_coding_workspace(&root.join("runtime.db"), spec)
                .unwrap(),
        );
        for phase in [
            BackgroundCodingSetupPhase::Published,
            BackgroundCodingSetupPhase::ChildBound,
        ] {
            journal
                .advance_background_coding_root(task_id, phase)
                .unwrap();
        }
        journal
            .mark_background_coding_task_started(task_id, 1)
            .unwrap();
        journal
            .record_background_coding_task_terminal(
                task_id,
                BackgroundCodingTaskState::Completed,
                &terminal.to_string(),
                Some(2),
            )
            .unwrap();
    }

    fn cli_coding_task_detail(runtime: &mut SessionRuntime, task_id: &str) -> String {
        let (mut output, mut diagnostics) = (Vec::new(), Vec::new());
        {
            let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
            cli.interactive = true;
            assert!(matches!(
                cli.line_action(runtime, format!("/tasks {task_id}\n").into_bytes())
                    .unwrap(),
                OwnerAction::Ignore
            ));
        }
        String::from_utf8(diagnostics).unwrap()
    }

    #[test]
    fn coding_task_detail_shows_original_settings_and_observed_usage_after_parent_changes() {
        use codepursuit_core::{ProviderUsage, UsageFinality, UsageSource};

        const TASK: &str = "coding-task-0123456789abcdef01234567";
        const CHILD: &str = "coding-0123456789abcdef01234567";
        let (root, runtime) = idle_runtime("coding-detail-original-usage");
        let root_guard = ReviewTestRoot(root.clone());
        let (mut journal, spec) = seed_cli_coding_task(&root, &runtime, TASK, CHILD, Some("high"));
        let usage = vec![
            ProviderUsage::new(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(12),
                Some(6),
                None,
                None,
                Some(18),
            )
            .unwrap();
            2
        ];
        settle_cli_coding_task(
            &root,
            &mut journal,
            &spec,
            serde_json::json!({
                "summary": "original work completed",
                "model_requests": 2,
                "tool_calls": 3,
                "usage": crate::view::provider_usage_views(&usage),
            }),
        );
        journal
            .update_model_settings_with_observation(
                codepursuit_core::ProviderModelIdentity::new("parent-current-model").unwrap(),
                Some("low".to_owned()),
                None,
                None,
                None,
                false,
            )
            .unwrap();
        drop(journal);
        let mut current = runtime
            .prepare_session(runtime.projection().session_id().clone())
            .unwrap();
        drop(runtime);
        assert_eq!(
            current
                .current_descriptor()
                .provider_target()
                .model()
                .as_str(),
            "parent-current-model"
        );
        assert_eq!(current.current_descriptor().reasoning_effort(), Some("low"));

        let text = cli_coding_task_detail(&mut current, TASK);
        assert!(text.contains(&format!("Coding task {TASK}")), "{text}");
        assert!(text.contains(&format!("child Session: {CHILD}")), "{text}");
        assert!(text.contains("task: implement the original task"), "{text}");
        assert!(text.contains("acceptance: check the result"), "{text}");
        assert!(text.contains("model: original-model · high"), "{text}");
        assert!(
            text.contains(&format!(
                "source: attempt={TASK}-attempt effect={TASK}-effect"
            )),
            "{text}"
        );
        assert!(text.contains("result: original work completed"), "{text}");
        assert!(text.contains("model requests: 2"), "{text}");
        assert!(text.contains("tool calls: 3"), "{text}");
        assert!(
            text.contains("observed usage: provider_reported/final · observations=2/2 (2 final) · input 24, output 12, total 36"),
            "{text}"
        );
        assert!(!text.contains("parent-current-model"), "{text}");
        assert!(!text.contains("· low"), "{text}");
        drop(current);
        drop(root_guard);
    }

    #[test]
    fn coding_task_detail_keeps_unsettled_missing_and_partial_usage_distinct() {
        use codepursuit_core::{ProviderUsage, UsageFinality, UsageSource};

        const TASK: &str = "coding-task-0123456789abcdef01234567";
        const CHILD: &str = "coding-0123456789abcdef01234567";
        const PARTIAL_TASK: &str = "coding-task-fedcba9876543210fedcba98";
        const PARTIAL_CHILD: &str = "coding-fedcba9876543210fedcba98";
        let (root, mut runtime) = idle_runtime("coding-detail-partial-usage");
        let root_guard = ReviewTestRoot(root.clone());
        let (mut journal, spec) = seed_cli_coding_task(&root, &runtime, TASK, CHILD, None);

        let pending = cli_coding_task_detail(&mut runtime, TASK);
        assert!(
            pending.contains("model: original-model · default (not selected)\n"),
            "{pending}"
        );
        assert!(
            pending.contains("observed usage: unavailable (task is not settled)"),
            "{pending}"
        );
        assert!(!pending.contains("model requests:"), "{pending}");
        assert!(!pending.contains("tool calls:"), "{pending}");

        settle_cli_coding_task(
            &root,
            &mut journal,
            &spec,
            serde_json::json!({"model_requests": 2, "tool_calls": 0, "usage": []}),
        );
        drop(journal);
        let missing = cli_coding_task_detail(&mut runtime, TASK);
        assert!(missing.contains("model requests: 2"), "{missing}");
        assert!(missing.contains("tool calls: 0"), "{missing}");
        assert!(
            missing.contains("observed usage: unavailable\n"),
            "{missing}"
        );
        assert!(!missing.contains("total 0"), "{missing}");

        let (mut journal, spec) = seed_cli_coding_task(
            &root,
            &runtime,
            PARTIAL_TASK,
            PARTIAL_CHILD,
            Some("default"),
        );
        let usage = vec![
            ProviderUsage::new(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(12),
                None,
                None,
                None,
                None,
            )
            .unwrap(),
            ProviderUsage::new(
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(8),
                Some(2),
                None,
                None,
                Some(10),
            )
            .unwrap(),
        ];
        settle_cli_coding_task(
            &root,
            &mut journal,
            &spec,
            serde_json::json!({
                "model_requests": 3,
                "tool_calls": 1,
                "usage": crate::view::provider_usage_views(&usage),
            }),
        );
        drop(journal);
        let partial = cli_coding_task_detail(&mut runtime, PARTIAL_TASK);
        assert!(
            partial.contains("model: original-model · default\n"),
            "{partial}"
        );
        assert!(!partial.contains("default (not selected)"), "{partial}");
        assert!(partial.contains("model requests: 3"), "{partial}");
        assert!(partial.contains("tool calls: 1"), "{partial}");
        assert!(partial.contains("observations=2/3 (2 final)"), "{partial}");
        assert!(partial.contains("input 20"), "{partial}");
        assert!(
            partial.contains("output 2 (1/2 reported observations)"),
            "{partial}"
        );
        assert!(
            partial.contains("total 10 (1/2 reported observations)"),
            "{partial}"
        );
        assert!(!partial.contains("cache read 0"), "{partial}");
        drop(runtime);
        drop(root_guard);
    }

    #[test]
    fn local_task_wait_keeps_cli_responsive_and_reports_one_current_result() {
        let (root, mut runtime) = idle_runtime("local-task-wait");
        let _root = ReviewTestRoot(root);
        let task_id = crate::task_wait::test_running_process_task(&mut runtime);
        let cursor = runtime.cursor();
        let (mut output, mut diagnostics) = (Vec::new(), Vec::new());
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;

        let line = |command: String| CliInput::Line(format!("{command}\n").into_bytes());
        cli.action(line(format!("/tasks wait {task_id} 0")), &mut runtime)
            .unwrap();
        cli.action(line(format!("/tasks wait {task_id} 100")), &mut runtime)
            .unwrap();
        assert!(cli.task_wait.is_pending());
        std::thread::sleep(Duration::from_millis(120));
        cli.action(
            CliInput::ActivityTick {
                provider_tick: false,
            },
            &mut runtime,
        )
        .unwrap();
        assert!(!cli.task_wait.is_pending());
        assert_eq!(
            runtime
                .background_process_task(&task_id)
                .unwrap()
                .state
                .as_str(),
            "running"
        );

        cli.action(line(format!("/tasks wait {task_id} 5000")), &mut runtime)
            .unwrap();
        cli.action(line(format!("/tasks wait {task_id} 0")), &mut runtime)
            .unwrap();
        assert!(cli.task_wait.is_pending());
        cli.action(line("/tasks".to_owned()), &mut runtime).unwrap();
        assert!(cli.task_wait.is_pending());
        runtime
            .mark_background_process_task_terminal(
                &task_id,
                codepursuit_storage::BackgroundProcessTaskState::Exited,
                r#"{"state":"exited","exit_code":7}"#,
            )
            .unwrap();
        std::thread::sleep(Duration::from_millis(60));
        cli.action(
            CliInput::ActivityTick {
                provider_tick: false,
            },
            &mut runtime,
        )
        .unwrap();
        cli.action(
            CliInput::ActivityTick {
                provider_tick: false,
            },
            &mut runtime,
        )
        .unwrap();
        assert!(!cli.task_wait.is_pending());
        assert_eq!(runtime.cursor(), cursor);
        let another = crate::task_wait::test_running_process_task(&mut runtime);
        cli.action(line(format!("/tasks wait {another}")), &mut runtime)
            .unwrap();
        assert!(cli.task_wait.is_pending());
        runtime
            .mark_background_process_task_terminal(
                &another,
                codepursuit_storage::BackgroundProcessTaskState::Exited,
                r#"{"state":"exited","exit_code":0}"#,
            )
            .unwrap();
        runtime.new_session().unwrap();
        cli.session_changed(&runtime, None).unwrap();
        assert!(!cli.task_wait.is_pending());
        cli.action(
            CliInput::ActivityTick {
                provider_tick: false,
            },
            &mut runtime,
        )
        .unwrap();
        drop(cli);

        let text = String::from_utf8(diagnostics).unwrap();
        assert_eq!(
            text.matches(&format!(
                "Task wait: {task_id}  state=running  (wait expired)"
            ))
            .count(),
            2,
            "{text}"
        );
        assert!(
            text.contains(&format!("Already waiting for {task_id}")),
            "{text}"
        );
        assert_eq!(
            text.matches(&format!("Task wait: {task_id}  state=exited  exit_code=7"))
                .count(),
            1,
            "{text}"
        );
        assert!(
            !text.contains(&format!("Task wait: {another}  state=")),
            "{text}"
        );
    }

    fn idle_runtime_with_policy(
        label: &str,
        tool_policy: crate::BuiltinToolPolicy,
        approval: crate::SessionApproval,
    ) -> (std::path::PathBuf, SessionRuntime) {
        let config =
            crate::ProductConfig::from_json(include_str!("../examples/config.v2.json")).unwrap();
        let root = std::env::temp_dir().join(format!(
            "codepursuit-cli-review-idle-{}-{}-{}",
            label,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let descriptor = codepursuit_storage::SessionDescriptor::new(
            config.provider_target().clone(),
            r#"{"schema_version":1}"#,
        )
        .unwrap();
        let runtime = SessionRuntime::create(
            root.join("runtime.db"),
            &root,
            config.session_id().clone(),
            config.workspace_id().clone(),
            &descriptor,
            tool_policy,
            approval,
            crate::WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        (root, runtime)
    }

    #[test]
    fn changes_result_from_old_session_is_ignored_after_adapter_replacement() {
        let (root, mut runtime) = idle_runtime("changes-old-session");
        let root_guard = ReviewTestRoot(root);
        let old_session = runtime.projection().session_id().clone();
        runtime.new_session().unwrap();
        let current_session = runtime.projection().session_id().clone();
        let workspace_id = runtime.workspace_handle().binding().workspace_id().clone();
        let result = |session_id, path: &str| ChangesResult {
            generation: 1,
            session_id,
            path: None,
            result: Ok((
                ChangeListing {
                    workspace_id: workspace_id.clone(),
                    scope: ChangeScope::Worktree,
                    base_commit: None,
                    base_ref_commit: None,
                    head_commit: None,
                    files: vec![crate::ChangeFile {
                        path: path.to_owned(),
                        status: "M".to_owned(),
                    }],
                },
                None,
            )),
        };
        let (mut output, mut diagnostics) = (Vec::new(), Vec::new());
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.cancel_changes_worker();
        assert_eq!(cli.changes_generation, 1);
        cli.changes_worker = Some(ProcessCancellation::default());
        cli.action(
            CliInput::Changes(Box::new(result(old_session, "old-session-only.txt"))),
            &mut runtime,
        )
        .unwrap();
        assert!(cli.changes_worker.is_some());
        cli.action(
            CliInput::Changes(Box::new(result(
                current_session.clone(),
                "current-session-only.txt",
            ))),
            &mut runtime,
        )
        .unwrap();
        assert!(cli.changes_worker.is_none());
        drop(cli);
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(!text.contains("old-session-only.txt"), "{text}");
        assert_eq!(
            text.matches("current-session-only.txt").count(),
            1,
            "{text}"
        );
        assert!(
            text.contains(&format!("Session: {}", current_session.as_str())),
            "{text}"
        );
        drop(runtime);
        drop(root_guard);
    }

    #[test]
    fn file_check_unicode_space_routes_through_cli_line() {
        let (root, mut runtime) = idle_runtime("file-check-unicode-space");
        let root_guard = ReviewTestRoot(root);
        let cursor = runtime.cursor();
        let (mut output, mut diagnostics) = (Vec::new(), Vec::new());
        {
            let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
            cli.interactive = true;
            assert!(matches!(
                cli.line_action(
                    &mut runtime,
                    "/changes　--check-files\n".as_bytes().to_vec()
                )
                .unwrap(),
                OwnerAction::Ignore
            ));
        }
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(text.contains("No recorded verification checks"), "{text}");
        assert_eq!(runtime.cursor(), cursor);
        drop(runtime);
        drop(root_guard);
    }

    #[test]
    fn file_check_copied_history_selection_with_spaced_call_id_reaches_cli_line() {
        use codepursuit_core::{ProviderEvent, ProviderTerminal, RuntimeStep, ToolHandlerReturn};

        let (root, mut runtime) = idle_runtime_with_policy(
            "file-check-spaced-call-id",
            crate::BuiltinToolPolicy::Coding,
            crate::SessionApproval::Full,
        );
        let _root = ReviewTestRoot(root.clone());
        std::fs::write(root.join("price.txt"), "price\n").unwrap();
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new("check-start").unwrap(),
                TurnId::new("check-turn").unwrap(),
                "verify the file".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("fixture turn must dispatch");
        };
        let tool_call_id = ToolCallId::new("call 1").unwrap();
        let workspace = runtime.workspace_handle();
        let workspace_id = workspace.binding().workspace_id().as_str();
        let arguments = serde_json::json!({
            "argv": ["/usr/bin/true"], "timeout_ms": 5000,
            "filesystem_scope": "host", "network_scope": "host",
            "baseline_files": [{"workspace_id": workspace_id, "path": "price.txt"}]
        })
        .to_string();
        let events = vec![
            ProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name: VERIFICATION_RUN_OPERATION.to_owned(),
            },
            ProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                fragment: arguments.clone(),
            },
            ProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                arguments,
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids: vec![tool_call_id.clone()],
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ];
        let RuntimeStep::EffectDispatch(dispatch) = runtime
            .complete_provider_step(attempt_id.clone(), Ok(events))
            .unwrap()
        else {
            panic!("verification must reach its effect boundary");
        };
        let effect_id = dispatch.request().effect().effect_id().clone();
        assert_eq!(effect_id.as_str(), "builtin-effect:call 1");
        let digest = dispatch.request().intent().digest().clone();
        let execution = crate::BuiltinToolExecutor::new(workspace.as_ref())
            .execute_intent(dispatch.request().intent())
            .unwrap();
        runtime
            .complete_effect_step(
                attempt_id,
                tool_call_id,
                digest,
                effect_id.clone(),
                Ok(ToolHandlerReturn::new(
                    effect_id,
                    execution.outcome(),
                    execution.result().clone(),
                )),
            )
            .unwrap();

        let (mut output, mut diagnostics) = (Vec::new(), Vec::new());
        {
            let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
            cli.interactive = true;
            cli.line_action(&mut runtime, b"/changes --check-files --list\n".to_vec())
                .unwrap();
        }
        let list = String::from_utf8(diagnostics).unwrap();
        let selection = list
            .lines()
            .find_map(|line| line.strip_prefix("  Select: "))
            .unwrap()
            .to_owned();
        let (mut output, mut diagnostics) = (Vec::new(), Vec::new());
        let (sender, receiver) = mpsc::sync_channel(1);
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.changes_sender = sender;
        cli.line_action(&mut runtime, format!("{selection}\n").into_bytes())
            .unwrap();
        assert!(
            cli.file_check_worker.is_some(),
            "the copied history line must start a comparison: {selection}"
        );
        let Ok(OwnerEvent::Input(CliInput::FileCheck(completion))) =
            receiver.recv_timeout(Duration::from_secs(5))
        else {
            panic!("file comparison did not finish");
        };
        cli.action(CliInput::FileCheck(completion), &mut runtime)
            .unwrap();
        drop(cli);
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(text.contains("Original check: passed"), "{text}");
        assert!(text.contains("price.txt"), "{text}");
        assert!(text.contains("after → last read: same version"), "{text}");
        drop(workspace);
        drop(runtime);
        drop(_root);
    }

    pub(crate) struct ReviewTestRoot(pub(crate) std::path::PathBuf);

    impl Drop for ReviewTestRoot {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.0) {
                if std::thread::panicking() {
                    eprintln!(
                        "failed to remove review test root {}: {error}",
                        self.0.display()
                    );
                } else {
                    panic!(
                        "failed to remove review test root {}: {error}",
                        self.0.display()
                    );
                }
            }
        }
    }

    pub(crate) fn pending_host_review_runtime(
        label: &str,
        input: &str,
    ) -> (ReviewTestRoot, SessionRuntime) {
        use codepursuit_core::{ProviderEvent, ProviderTerminal, RuntimeProgress, RuntimeStep};
        use codepursuit_protocol::AssistantItemId;
        use codepursuit_testkit::{
            FixtureProvider, FixtureProviderExchange, FixtureProviderRequest,
        };

        let config =
            crate::ProductConfig::from_json(include_str!("../examples/config.v2.json")).unwrap();
        let path = std::env::temp_dir().join(format!(
            "codepursuit-cli-auto-review-{}-{}-{}",
            label,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        let root = ReviewTestRoot(path);
        let descriptor = codepursuit_storage::SessionDescriptor::new(
            config.provider_target().clone(),
            r#"{"schema_version":1}"#,
        )
        .unwrap();
        let mut runtime = SessionRuntime::create(
            root.0.join("runtime.db"),
            &root.0,
            config.session_id().clone(),
            config.workspace_id().clone(),
            &descriptor,
            crate::BuiltinToolPolicy::Coding,
            crate::SessionApproval::Auto,
            crate::WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let reviewer_attempt = ModelAttemptId::new("permission-review-1").unwrap();
        let reviewer = FixtureProvider::new(vec![FixtureProviderExchange {
            expected_request: FixtureProviderRequest::Start {
                attempt_id: reviewer_attempt.clone(),
            },
            events: vec![
                ProviderEvent::AssistantTextDelta {
                    attempt_id: reviewer_attempt.clone(),
                    assistant_item_id: AssistantItemId::new("review-response").unwrap(),
                    fragment: "not a valid review decision".to_owned(),
                },
                ProviderEvent::TransportEnded {
                    attempt_id: reviewer_attempt.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id: reviewer_attempt,
                    terminal: ProviderTerminal::completed(),
                },
            ],
        }]);
        runtime.attach_permission_reviewer(crate::permission::PermissionReviewerHandle::new(
            Box::new(reviewer),
        ));
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new("cli-auto-review-start").unwrap(),
                TurnId::new("cli-auto-review-turn").unwrap(),
                input.to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the fixture turn must dispatch to the Provider");
        };
        let tool_call_id = ToolCallId::new("cli-auto-review-call").unwrap();
        let arguments = r#"{"schema_version":1,"argv":["/bin/true"],"timeout_ms":2000,"filesystem_scope":"host","network_scope":"host"}"#;
        let events = vec![
            ProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name: crate::PROCESS_RUN_OPERATION.to_owned(),
            },
            ProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                fragment: arguments.to_owned(),
            },
            ProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                arguments: arguments.to_owned(),
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids: vec![tool_call_id],
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ];
        assert!(matches!(
            runtime.complete_provider_step(attempt_id, Ok(events)),
            Ok(RuntimeStep::Blocked(
                RuntimeProgress::ApprovalPending { .. }
            ))
        ));
        (root, runtime)
    }

    fn complete_invalid_review(
        runtime: &mut SessionRuntime,
        request: crate::session::AutoReviewRequest,
    ) {
        request.reviewer.prepare_review_dispatch();
        let decision = request
            .reviewer
            .review(&request.intent, &request.user_request);
        assert!(matches!(
            &decision,
            Ok(crate::permission::ReviewDecision::Uncertain { reason })
                if reason == "reviewer returned an invalid decision format"
        ));
        assert!(matches!(
            runtime.complete_auto_review(request, decision),
            Ok(codepursuit_core::RuntimeStep::Blocked(
                codepursuit_core::RuntimeProgress::ApprovalPending { .. }
            ))
        ));
    }

    #[derive(Default)]
    pub(crate) struct StartupNoRequests {
        pub(crate) preparations: Arc<AtomicU64>,
        pub(crate) requests: Arc<AtomicU64>,
    }

    impl codepursuit_core::ProviderPort for StartupNoRequests {
        fn send(
            &mut self,
            _request: codepursuit_core::ProviderRequest,
        ) -> Result<Vec<codepursuit_core::ProviderEvent>, codepursuit_core::RuntimePortError>
        {
            self.requests.fetch_add(1, Ordering::Relaxed);
            Err(codepursuit_core::RuntimePortError::new(
                "a reopened pending approval must not dispatch a Provider request",
            ))
        }

        fn cancel(
            &mut self,
            _attempt_id: &ModelAttemptId,
        ) -> Result<codepursuit_core::ProviderCancellationOutcome, codepursuit_core::RuntimePortError>
        {
            Ok(codepursuit_core::ProviderCancellationOutcome::LocalTransportAborted)
        }
    }

    impl CancellableProviderPort for StartupNoRequests {
        type Cancellation = ProcessCancellation;

        fn prepare_dispatch(&mut self) -> Self::Cancellation {
            self.preparations.fetch_add(1, Ordering::Relaxed);
            ProcessCancellation::default()
        }
    }

    #[test]
    fn research_approval_displays_all_exact_urls_after_workspace_and_reference_scope() {
        use codepursuit_core::{ProviderEvent, ProviderTerminal, RuntimeProgress, RuntimeStep};
        use codepursuit_platform::ReferenceDirectory;

        let (root, mut runtime) = idle_runtime_with_policy(
            "research-web-approval",
            crate::BuiltinToolPolicy::Coding,
            crate::SessionApproval::Ask,
        );
        let _root = ReviewTestRoot(root.clone());
        let references_root = root.with_extension("references");
        std::fs::create_dir(&references_root).unwrap();
        let _references_root = ReviewTestRoot(references_root.clone());
        let references = ["one", "two", "three"]
            .into_iter()
            .map(|id| {
                let path = references_root.join(id);
                std::fs::create_dir(&path).unwrap();
                ReferenceDirectory::open(id, path).unwrap()
            })
            .collect();
        let registry = crate::research::ResearchRegistry::new(
            runtime.workspace_handle(),
            root.join("research"),
            runtime.projection().session_id().clone(),
            runtime.current_descriptor().clone(),
            crate::WorkspaceInstructionPolicy::Disabled,
            |_, _, _, _| {
                Err(codepursuit_core::RuntimePortError::new(
                    "the pending approval must not dispatch a child",
                ))
            },
        )
        .with_roots(None, Arc::new(references));
        runtime.attach_research_registry(Arc::new(registry));

        let long_path = "a".repeat(320);
        let proposed = format!("HTTPS://EXAMPLE.COM:443/{long_path}/guide?version=2&view=full");
        let selected = format!("https://example.com/{long_path}/guide?version=2&view=full");
        let second = "https://example.com/guide?version=3&view=compact";
        let arguments = serde_json::json!({
            "task": "Read the selected documentation",
            "reference_ids": ["one", "two", "three"],
            "web_urls": [proposed, second],
        })
        .to_string();
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new("research-web-start").unwrap(),
                TurnId::new("research-web-turn").unwrap(),
                "Investigate the selected sources".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("the fixture turn must dispatch to the Provider");
        };
        let call = ToolCallId::new("research-web-call").unwrap();
        let events = vec![
            ProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: call.clone(),
                name: crate::research::RESEARCH_OPERATION.to_owned(),
            },
            ProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: call.clone(),
                fragment: arguments.clone(),
            },
            ProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: call.clone(),
                arguments,
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids: vec![call],
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ];
        assert!(matches!(
            runtime.complete_provider_step(attempt_id, Ok(events)),
            Ok(RuntimeStep::Blocked(
                RuntimeProgress::ApprovalPending { .. }
            ))
        ));

        let mut view = runtime.product_view();
        let tool = view
            .items
            .iter()
            .find_map(|item| match &item.content {
                ProductViewContent::Tool(tool)
                    if tool.operation == crate::research::RESEARCH_OPERATION =>
                {
                    Some(tool)
                }
                _ => None,
            })
            .expect("the research intent must be pending approval");
        assert_eq!(tool.resources.len(), 6);
        assert!(tool.resources[0].starts_with("workspace:"));
        for (resource, id) in tool.resources[1..4].iter().zip(["one", "two", "three"]) {
            assert!(resource.starts_with(&format!("reference:{id}:")));
        }
        assert_eq!(tool.resources[4], selected);
        assert_eq!(tool.resources[5], second);
        let scope = approval_workspace_scope(&tool.resources);
        assert_eq!(scope, tool.resources.join(", "));

        // Supply the normalized grant as it will be projected by the research planner.
        let sources = (0..6)
            .map(|index| {
                let server = format!("server-{index}");
                let native_tool = format!("search_{index}");
                let endpoint =
                    format!("https://{server}.example.test/{long_path}/mcp/version/1/view/full");
                serde_json::json!({
                    "server": server,
                    "tool": native_tool,
                    "configuration": {
                        "id": server,
                        "transport": "streamable_http",
                        "url": endpoint,
                        "plan_search_tool": native_tool,
                    },
                    "authentication": "anonymous",
                    "resource": format!("mcp:{server}:{endpoint}"),
                    "endpoint": endpoint,
                })
            })
            .collect::<Vec<_>>();
        let tool = view
            .items
            .iter_mut()
            .find_map(|item| match &mut item.content {
                ProductViewContent::Tool(tool)
                    if tool.operation == crate::research::RESEARCH_OPERATION =>
                {
                    Some(tool)
                }
                _ => None,
            })
            .unwrap();
        let mut arguments: serde_json::Value = serde_json::from_str(&tool.arguments).unwrap();
        arguments["mcp_search_sources"] = serde_json::json!(sources);
        tool.arguments = arguments.to_string();

        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, view);
        cli.interactive = true;
        cli.interactive_approval = true;
        cli.prompt(&runtime).unwrap();
        focus_approval(&mut cli, &mut runtime);
        drop(cli);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(diagnostics.contains("Approval required"), "{diagnostics}");
        assert!(!diagnostics.contains("plan_search_tool"));
        assert!(!diagnostics.contains("root_grant"));
        assert!(diagnostics.contains("Read the selected documentation"));
        assert!(!diagnostics.contains("configuration"));
        let (diagnostics, review) = diagnostics.split_once("Approval waiting.").unwrap();
        let original = diagnostics.split_once("Approval required\n").unwrap().1;
        assert!(
            review
                .split_once("Approval code: ")
                .unwrap()
                .0
                .ends_with(original)
        );
        assert!(diagnostics.contains(&format!("  workspace scope: {scope}")));
        let displayed_urls = diagnostics
            .lines()
            .filter_map(|line| line.strip_prefix("  web URL: "))
            .collect::<Vec<_>>();
        assert_eq!(displayed_urls, vec![selected.as_str(), second]);
        let displayed_sources = diagnostics
            .lines()
            .filter_map(|line| line.strip_prefix("  MCP search source: "))
            .collect::<Vec<_>>();
        let sources = arguments["mcp_search_sources"].as_array().unwrap();
        assert_eq!(displayed_sources.len(), sources.len());
        for (displayed, source) in displayed_sources.iter().zip(sources) {
            assert_eq!(
                *displayed,
                format!(
                    "server: {}; native tool: {}; authentication: anonymous; endpoint: {}",
                    source["server"].as_str().unwrap(),
                    source["tool"].as_str().unwrap(),
                    source["endpoint"].as_str().unwrap()
                )
            );
        }
        assert!(
            diagnostics.contains("any values for all of its existing parameters"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("queries and other parameters"),
            "{diagnostics}"
        );
        assert!(diagnostics.contains("multiple times"), "{diagnostics}");
        assert!(
            diagnostics.contains("separately selected web URLs"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("no Workspace editing or commands"),
            "{diagnostics}"
        );
        drop(runtime);
    }

    #[test]
    fn uncertain_review_without_usage_reports_it_once_at_the_same_cursor() {
        let (_root, mut runtime) =
            pending_host_review_runtime("uncertain-notice", "Run the requested host command.");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.interactive_approval = true;
        let cursor = runtime.cursor();
        let revision = runtime.projection().revision();
        let approval = adapter
            .view
            .runtime
            .turn
            .as_ref()
            .unwrap()
            .pending_approvals
            .first()
            .unwrap()
            .clone();
        assert!(runtime.auto_review_eligible());
        assert!(matches!(
            adapter.state_changed(&runtime, cursor).unwrap(),
            OwnerControl::Continue
        ));
        let target = adapter.parent_target().unwrap();
        assert!(!adapter.approval_focus.is_shown(&target));
        let crate::session::AutoReviewPreparation::Ready(request) = runtime.prepare_auto_review()
        else {
            panic!("the complete review context must be ready");
        };
        let request = *request;
        assert!(matches!(
            adapter.state_changed(&runtime, cursor).unwrap(),
            OwnerControl::Continue
        ));

        complete_invalid_review(&mut runtime, request);
        assert_eq!(runtime.cursor(), cursor);
        assert_eq!(runtime.projection().revision(), revision);
        assert!(matches!(
            adapter.state_changed(&runtime, cursor).unwrap(),
            OwnerControl::Continue
        ));
        assert_eq!(
            adapter
                .view
                .runtime
                .turn
                .as_ref()
                .unwrap()
                .pending_approvals
                .first(),
            Some(&approval)
        );
        adapter.state_changed(&runtime, cursor).unwrap();
        drop(adapter);

        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert_eq!(
            diagnostics
                .matches("Automatic permission review uncertain:")
                .count(),
            1,
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("manual approval remains available (usage not reported)"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("reviewer returned an invalid decision format"),
            "{diagnostics}"
        );
        assert_eq!(
            diagnostics.matches("Approval required").count(),
            1,
            "{diagnostics}"
        );
    }

    #[test]
    fn json_republishes_uncertain_review_once_without_a_cursor_change() {
        let (_root, mut runtime) =
            pending_host_review_runtime("uncertain-json", "Run the requested host command.");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.json = true;
        let cursor = runtime.cursor();
        let revision = runtime.projection().revision();
        let crate::session::AutoReviewPreparation::Ready(request) = runtime.prepare_auto_review()
        else {
            panic!("the complete review context must be ready");
        };
        let request = *request;
        assert!(matches!(
            adapter.state_changed(&runtime, cursor).unwrap(),
            OwnerControl::Continue
        ));

        complete_invalid_review(&mut runtime, request);
        assert_eq!(runtime.cursor(), cursor);
        assert_eq!(runtime.projection().revision(), revision);
        assert!(matches!(
            adapter.state_changed(&runtime, cursor).unwrap(),
            OwnerControl::Exit
        ));
        adapter.state_changed(&runtime, cursor).unwrap();
        drop(adapter);

        let snapshots: Vec<serde_json::Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(snapshots.len(), 2, "{snapshots:?}");
        assert_eq!(snapshots[0]["cursor"], snapshots[1]["cursor"]);
        assert_eq!(
            snapshots[0]["runtime"]["revision"],
            snapshots[1]["runtime"]["revision"]
        );
        assert_eq!(snapshots[0]["permission_review"]["status"], "pending");
        assert_eq!(snapshots[1]["permission_review"]["status"], "uncertain");
        assert_eq!(
            snapshots[1]["permission_review"]["reason"],
            "reviewer returned an invalid decision format"
        );
        assert_eq!(
            snapshots[1]["permission_review"]["usage"],
            serde_json::json!([])
        );
        assert_eq!(
            snapshots[0]["runtime"]["turn"]["pending_approvals"],
            snapshots[1]["runtime"]["turn"]["pending_approvals"]
        );
    }

    #[test]
    fn reopened_incomplete_auto_review_exits_noninteractive_cli_with_original_approval() {
        const REASON: &str = "Automatic review was not started because the retained user messages do not fit in its context limit. Review this request manually.";

        let input = format!("{} Do not run the host command.", "x".repeat(18_000));
        let (root, runtime) = pending_host_review_runtime("reopen-noninteractive", &input);
        let cursor = runtime.cursor();
        let original_view = runtime.product_view();
        let original_approval = original_view
            .runtime
            .turn
            .as_ref()
            .unwrap()
            .pending_approvals
            .first()
            .unwrap()
            .clone();
        drop(runtime);

        let config =
            crate::ProductConfig::from_json(include_str!("../examples/config.v2.json")).unwrap();
        let descriptor = codepursuit_storage::SessionDescriptor::new(
            config.provider_target().clone(),
            r#"{"schema_version":1}"#,
        )
        .unwrap();
        let mut runtime = SessionRuntime::open(
            root.0.join("runtime.db"),
            &root.0,
            config.session_id().clone(),
            config.workspace_id().clone(),
            &descriptor,
            crate::BuiltinToolPolicy::Coding,
            crate::SessionApproval::Auto,
            crate::WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        assert!(runtime.product_view().items.iter().any(|item| {
            matches!(&item.content, ProductViewContent::User { text, .. } if text == &input)
        }));
        let reviewer = StartupNoRequests::default();
        let reviewer_preparations = Arc::clone(&reviewer.preparations);
        let reviewer_requests = Arc::clone(&reviewer.requests);
        runtime.attach_permission_reviewer(crate::permission::PermissionReviewerHandle::new(
            Box::new(reviewer),
        ));
        let mut provider = StartupNoRequests::default();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.one_turn = true;
        adapter.json = true;
        let (sender, receiver) = mpsc::sync_channel(1);
        sender
            .send(OwnerEvent::Input(CliInput::Prompt(b"continue".to_vec())))
            .unwrap();
        let result = serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(adapter.exit, Some(RunExit::ActionRequired));
        assert!(matches!(
            receiver.try_recv(),
            Ok(OwnerEvent::Input(CliInput::Prompt(prompt))) if prompt.as_slice() == b"continue"
        ));
        assert_eq!(
            finish_cli_owner(&runtime, &mut adapter, result).unwrap(),
            RunExit::ActionRequired
        );
        drop(adapter);

        let snapshots: Vec<serde_json::Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(snapshots.len(), 1, "{snapshots:?}");
        let rejection = &snapshots[0];
        assert_eq!(rejection["kind"], "run.rejected");
        assert_eq!(rejection["problem"]["code"], "session.action_required");
        assert_eq!(rejection["turn_created"], false);
        assert_eq!(rejection["provider_dispatched"], false);
        assert!(rejection.get("runtime").is_none());
        let snapshot = serde_json::to_value(runtime.product_view()).unwrap();
        assert_eq!(snapshot["cursor"], serde_json::json!(cursor.0));
        assert_eq!(snapshot["permission_review"]["status"], "uncertain");
        assert_eq!(snapshot["permission_review"]["reason"], REASON);
        assert_eq!(
            snapshot["permission_review"]["usage"],
            serde_json::json!([])
        );
        assert_eq!(
            snapshot["permission_review"]["intent_digest"],
            original_approval.intent_digest
        );
        let pending = snapshot["runtime"]["turn"]["pending_approvals"]
            .as_array()
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0]["approval_id"],
            original_approval.approval_id.as_str()
        );
        assert_eq!(
            pending[0]["tool_call_id"],
            original_approval.tool_call_id.as_str()
        );
        assert_eq!(pending[0]["intent_digest"], original_approval.intent_digest);
        assert_eq!(runtime.cursor(), cursor);
        assert!(!runtime.auto_review_eligible());
        assert_eq!(reviewer_preparations.load(Ordering::Relaxed), 0);
        assert_eq!(reviewer_requests.load(Ordering::Relaxed), 0);
        assert_eq!(provider.preparations.load(Ordering::Relaxed), 0);
        assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
        let call = runtime
            .projection()
            .current_turn()
            .unwrap()
            .attempts()
            .iter()
            .flat_map(|attempt| attempt.tool_calls())
            .find(|call| call.tool_call_id() == &original_approval.tool_call_id)
            .unwrap();
        assert!(call.effects().is_empty());
        assert_eq!(call.approval().unwrap().decision(), None);
    }

    #[test]
    fn reopened_auto_approval_keeps_cli_durable_follow_up_paused() {
        use codepursuit_core::{
            ProviderEvent, ProviderTerminal, RuntimeProgress, RuntimeStep, TurnTerminalState,
        };
        use codepursuit_protocol::AssistantItemId;

        let input = format!("{} Do not run the host command.", "x".repeat(18_000));
        let (root, mut runtime) = pending_host_review_runtime("reopen-paused-queue", &input);
        let queued = runtime
            .enqueue_follow_up("sentinel follow-up".to_owned(), Vec::new(), false)
            .unwrap();
        let original = runtime
            .product_view()
            .runtime
            .turn
            .unwrap()
            .pending_approvals[0]
            .clone();
        drop(runtime);

        let config =
            crate::ProductConfig::from_json(include_str!("../examples/config.v2.json")).unwrap();
        let descriptor = codepursuit_storage::SessionDescriptor::new(
            config.provider_target().clone(),
            r#"{"schema_version":1}"#,
        )
        .unwrap();
        let mut runtime = SessionRuntime::open(
            root.0.join("runtime.db"),
            &root.0,
            config.session_id().clone(),
            config.workspace_id().clone(),
            &descriptor,
            crate::BuiltinToolPolicy::Coding,
            crate::SessionApproval::Auto,
            crate::WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let reviewer = StartupNoRequests::default();
        let reviewer_preparations = Arc::clone(&reviewer.preparations);
        let reviewer_requests = Arc::clone(&reviewer.requests);
        runtime.attach_permission_reviewer(crate::permission::PermissionReviewerHandle::new(
            Box::new(reviewer),
        ));
        let mut provider = StartupNoRequests::default();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.interactive_approval = true;
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.send(OwnerEvent::Eof).unwrap();
        serve_owner(
            &mut runtime,
            &mut provider,
            &mut adapter,
            &sender,
            &receiver,
        )
        .unwrap();

        let paused_after_start = adapter.queue_paused;
        let restored_queue: Vec<_> = adapter
            .follow_ups
            .iter()
            .map(|item| (item.queue_id.clone(), item.input.clone()))
            .collect();
        assert_eq!(
            restored_queue,
            vec![(queued.queue_id.clone(), queued.input.clone())]
        );
        assert_eq!(
            adapter
                .view
                .runtime
                .turn
                .as_ref()
                .unwrap()
                .pending_approvals
                .first(),
            Some(&original)
        );
        assert_eq!(
            adapter.view.permission_review.as_ref().unwrap().status,
            crate::PermissionReviewStatusView::Uncertain
        );
        assert_eq!(reviewer_preparations.load(Ordering::Relaxed), 0);
        assert_eq!(reviewer_requests.load(Ordering::Relaxed), 0);
        assert_eq!(provider.preparations.load(Ordering::Relaxed), 0);
        assert_eq!(provider.requests.load(Ordering::Relaxed), 0);

        // EOF closed the first input stream. A new interface must display
        // the retained approval before it can take a fresh decision.
        assert!(adapter.input_closed);
        drop(adapter);
        let mut adapter = self::adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.interactive_approval = true;
        adapter.initial_state(&runtime).unwrap();
        let code = focus_approval(&mut adapter, &mut runtime);
        let OwnerAction::Command {
            command:
                RuntimeCommand::Approval {
                    command_id,
                    approval_id,
                    intent_digest,
                    decision,
                    rejection_note,
                    ..
                },
            ..
        } = adapter
            .action(
                CliInput::Line(format!("/{code} deny\n").into_bytes()),
                &mut runtime,
            )
            .unwrap()
        else {
            panic!("the CLI must route denial to the pending approval");
        };
        assert_eq!(approval_id, original.approval_id);
        assert_eq!(intent_digest.as_str(), original.intent_digest);
        assert_eq!(decision, ApprovalDecision::Deny);
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .approval_step(
                command_id,
                approval_id,
                intent_digest,
                decision,
                rejection_note,
            )
            .unwrap()
        else {
            panic!("denying the approval must continue the original Turn");
        };
        let assistant_id = AssistantItemId::new("queue-reopen-denial-response").unwrap();
        let completion = vec![
            ProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_id.clone(),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_id.clone(),
                fragment: "The command was denied.".to_owned(),
            },
            ProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: assistant_id.clone(),
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: vec![assistant_id],
                tool_call_ids: Vec::new(),
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ];
        assert!(matches!(
            runtime.complete_provider_step(attempt_id, Ok(completion)),
            Ok(RuntimeStep::Blocked(RuntimeProgress::Terminal(
                TurnTerminalState::Committed
            )))
        ));
        adapter.state_changed(&runtime, runtime.cursor()).unwrap();
        let next = adapter.queued_follow_up(&runtime).unwrap();
        assert!(
            paused_after_start,
            "reopened queue was not paused; committed-turn polling returned an action: {}",
            next.is_some()
        );
        assert!(
            next.is_none(),
            "the old follow-up must wait for /queue send"
        );
        let durable = runtime.follow_up_queue().unwrap();
        assert_eq!(durable.len(), 1);
        assert_eq!(durable[0].queue_id, queued.queue_id);
        assert_eq!(durable[0].input, queued.input);
        assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn shell_role_uses_the_same_ordinary_draft_for_autosave_close_and_switch() {
        let (root, mut runtime) = idle_runtime("autosave-shell-projection");
        runtime
            .save_input_draft("ordinary body".to_owned(), Vec::new())
            .unwrap();
        let session_id = runtime.projection().session_id().clone();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.restore_input_draft(&runtime).unwrap();
        adapter
            .attachment_action(
                &mut runtime,
                AttachmentCommand::Attach("first.txt".to_owned()),
            )
            .unwrap();
        assert!(matches!(
            adapter.local_shell_submission("! echo shell").unwrap(),
            Some(OwnerAction::Ignore)
        ));
        adapter
            .attachment_action(
                &mut runtime,
                AttachmentCommand::Attach("second.txt".to_owned()),
            )
            .unwrap();
        adapter
            .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
            .unwrap();
        let saved = runtime.input_draft().unwrap().unwrap();
        assert_eq!(saved.input, "ordinary body");
        assert_eq!(saved.attachments.len(), 2);
        let snapshot = adapter.input_snapshot().unwrap();
        assert_eq!(snapshot.composer, saved);
        runtime.save_interactive_input_snapshot(&snapshot).unwrap();
        adapter.input_snapshot_saved(&runtime).unwrap();
        runtime.new_session().unwrap();
        adapter.session_changed(&runtime, None).unwrap();
        let cached = adapter.session_drafts.get(&session_id).unwrap();
        assert_eq!(cached.rejected_input.as_deref(), Some("ordinary body"));
        assert_eq!(cached.attachments.len(), 2);
        drop(adapter);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn accepted_shell_start_preserves_the_saved_ordinary_draft_on_reopen() {
        for render_state_change in [false, true] {
            let (root, mut runtime) = idle_runtime_with_policy(
                if render_state_change {
                    "shell-saved-draft-after-render"
                } else {
                    "shell-saved-draft-immediate-reopen"
                },
                crate::BuiltinToolPolicy::Coding,
                crate::SessionApproval::Full,
            );
            runtime
                .save_input_draft("previous ordinary draft".to_owned(), Vec::new())
                .unwrap();
            let saved = runtime.input_draft().unwrap().unwrap();
            let session_id = runtime.projection().session_id().clone();
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
            adapter.interactive = true;
            adapter.restore_input_draft(&runtime).unwrap();
            let Some(OwnerAction::LocalShell { command, source }) =
                adapter.local_shell_submission("! sleep 30").unwrap()
            else {
                panic!("a shell command without attachments should be accepted for startup");
            };
            assert_eq!(
                runtime
                    .start_local_shell_with_consumption(
                        CommandId::new("shell-preserves-draft-start").unwrap(),
                        codepursuit_protocol::LocalShellStartedPayload {
                            turn_id: TurnId::new("shell-preserves-draft-turn").unwrap(),
                            command,
                            scope: codepursuit_protocol::LocalShellScope::Host,
                        },
                        source.as_ref(),
                    )
                    .unwrap(),
                codepursuit_core::JournalCommit::Committed
            );
            if render_state_change {
                adapter.state_changed(&runtime, runtime.cursor()).unwrap();
                assert_eq!(
                    adapter.rejected_input.as_deref(),
                    Some("previous ordinary draft")
                );
                assert_eq!(
                    adapter.composer_autosave.status(),
                    ComposerAutosaveStatus::Saved {
                        version: saved.version
                    }
                );
            }
            drop(adapter);
            drop(runtime);

            let config =
                crate::ProductConfig::from_json(include_str!("../examples/config.v2.json"))
                    .unwrap();
            let descriptor = codepursuit_storage::SessionDescriptor::new(
                config.provider_target().clone(),
                r#"{"schema_version":1}"#,
            )
            .unwrap();
            let reopened = SessionRuntime::open(
                root.join("runtime.db"),
                &root,
                session_id,
                config.workspace_id().clone(),
                &descriptor,
                crate::BuiltinToolPolicy::Coding,
                crate::SessionApproval::Full,
                crate::WorkspaceInstructionPolicy::Disabled,
            )
            .unwrap();
            assert_eq!(reopened.input_draft().unwrap(), Some(saved));
            drop(reopened);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn composer_save_failures_pause_until_explicit_retry() {
        for unknown in [false, true] {
            let (root, mut runtime) = idle_runtime(if unknown {
                "autosave-unknown"
            } else {
                "autosave-failed"
            });
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
            adapter.interactive = true;
            adapter.restore_input_draft(&runtime).unwrap();
            let cursor = runtime.cursor();
            let connection = rusqlite::Connection::open(root.join("runtime.db")).unwrap();
            if unknown {
                connection.execute_batch(
                    "CREATE TABLE autosave_parent(id INTEGER PRIMARY KEY);
                     CREATE TABLE autosave_child(id INTEGER REFERENCES autosave_parent(id) DEFERRABLE INITIALLY DEFERRED);
                     CREATE TRIGGER autosave_failure AFTER INSERT ON session_input_drafts
                     BEGIN INSERT INTO autosave_child VALUES (1); END;"
                ).unwrap();
            } else {
                connection
                    .execute_batch(
                        "CREATE TRIGGER autosave_failure BEFORE INSERT ON session_input_drafts
                     BEGIN SELECT RAISE(ABORT, 'forced autosave failure'); END;",
                    )
                    .unwrap();
            }
            adapter
                .attachment_action(
                    &mut runtime,
                    AttachmentCommand::Attach("first.txt".to_owned()),
                )
                .unwrap();
            adapter
                .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
                .unwrap();
            assert!(
                matches!(adapter.composer_autosave.status(), ComposerAutosaveStatus::Failed { outcome_unknown, .. } if outcome_unknown == unknown)
            );
            connection
                .execute_batch("DROP TRIGGER autosave_failure;")
                .unwrap();
            adapter
                .attachment_action(
                    &mut runtime,
                    AttachmentCommand::Attach("second.txt".to_owned()),
                )
                .unwrap();
            adapter
                .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(10))
                .unwrap();
            assert!(runtime.input_draft().unwrap().is_none());
            adapter.save_ordinary_composer(&mut runtime).unwrap();
            assert_eq!(runtime.input_draft().unwrap().unwrap().attachments.len(), 2);
            assert_eq!(runtime.cursor(), cursor);
            assert!(runtime.follow_up_queue().unwrap().is_empty());
            drop(adapter);
            assert_eq!(
                String::from_utf8(diagnostics)
                    .unwrap()
                    .matches("Automatic saving is paused")
                    .count(),
                1
            );
            drop(connection);
            drop(runtime);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn exit_without_saving_and_switch_do_not_flush_due_autosave() {
        for switch in [false, true] {
            let (root, mut runtime) = idle_runtime(if switch {
                "autosave-switch"
            } else {
                "autosave-no-save-exit"
            });
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
            adapter.interactive = true;
            adapter.restore_input_draft(&runtime).unwrap();
            adapter
                .attachment_action(
                    &mut runtime,
                    AttachmentCommand::Attach("pending.txt".to_owned()),
                )
                .unwrap();
            adapter.composer_autosave.reset(0);
            adapter.composer_autosave.observe(
                adapter.composer_version,
                Instant::now() - Duration::from_secs(3),
            );
            let command = if switch {
                "/new"
            } else {
                "/exit --without-saving"
            };
            let action = adapter
                .action(CliInput::Line(command.as_bytes().to_vec()), &mut runtime)
                .unwrap();
            assert!(matches!(
                action,
                OwnerAction::SwitchSession { .. } | OwnerAction::ExitWithoutSaving
            ));
            assert!(runtime.input_draft().unwrap().is_none());
            drop(adapter);
            drop(runtime);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn accepted_composer_is_not_revived_by_a_pending_autosave() {
        let (root, mut runtime) = idle_runtime("autosave-accepted");
        runtime
            .save_input_draft("older draft".to_owned(), Vec::new())
            .unwrap();
        let old = runtime.input_draft().unwrap().unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.restore_input_draft(&runtime).unwrap();
        adapter.rejected_input = Some("accepted draft".to_owned());
        adapter.advance_composer_version();
        adapter.observe_composer_change();
        let action = adapter
            .semantic_input(&mut runtime, "accepted draft".to_owned(), false)
            .unwrap();
        let OwnerAction::InteractiveCommand {
            command:
                RuntimeCommand::StartTurn {
                    command_id,
                    turn_id,
                    input,
                    attachments,
                    ..
                },
            source,
            ..
        } = action
        else {
            panic!("the draft should be reserved for explicit submission");
        };
        assert!(matches!(
            runtime
                .start_turn_step_with_consumption(command_id, turn_id, input, attachments, source)
                .unwrap(),
            codepursuit_core::RuntimeStep::ProviderDispatch { .. }
        ));
        adapter
            .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
            .unwrap();
        assert!(runtime.input_draft().unwrap().is_none());
        assert!(runtime.save_composer_draft(&old).is_err());
        drop(adapter);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unconfirmed_composer_retry_uses_original_command_and_saves_newer_edit() {
        let (root, mut runtime) = idle_runtime("reservation-retry-composer");
        runtime
            .save_input_draft("earlier draft".to_owned(), Vec::new())
            .unwrap();
        let connection = rusqlite::Connection::open(root.join("runtime.db")).unwrap();
        connection.execute_batch(
            "CREATE TABLE reservation_parent(id INTEGER PRIMARY KEY);
             CREATE TABLE reservation_child(id INTEGER REFERENCES reservation_parent(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER fail_reservation AFTER INSERT ON recovered_inputs
             WHEN NEW.input = 'original request'
             BEGIN INSERT INTO reservation_child VALUES (1); END;"
        ).unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.restore_input_draft(&runtime).unwrap();

        assert!(matches!(
            adapter
                .semantic_input(&mut runtime, "original request".to_owned(), false)
                .unwrap(),
            OwnerAction::Ignore
        ));
        let submitted_version = adapter.composer_version;
        let original_attempt = runtime
            .unconfirmed_input_reservation()
            .unwrap()
            .input
            .attempt
            .clone();
        assert!(matches!(
            adapter
                .semantic_input(&mut runtime, "original request".to_owned(), false)
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(adapter.composer_version, submitted_version);
        assert!(matches!(
            adapter
                .semantic_input(&mut runtime, "newer draft".to_owned(), false)
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(adapter.composer_version, submitted_version + 1);
        adapter
            .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
            .unwrap();
        assert!(matches!(
            adapter.composer_autosave.status(),
            ComposerAutosaveStatus::Failed { .. }
        ));

        connection
            .execute_batch("DROP TRIGGER fail_reservation;")
            .unwrap();
        let action = adapter
            .line_action(&mut runtime, b"/retry".to_vec())
            .unwrap();
        let OwnerAction::InteractiveCommand {
            command:
                RuntimeCommand::StartTurn {
                    command_id,
                    turn_id,
                    input,
                    ..
                },
            source: Some(InputConsumption::Pending { .. }),
            ..
        } = action
        else {
            panic!("retry should dispatch the confirmed original command");
        };
        assert_eq!(
            original_attempt,
            InputAttempt::StartTurn {
                command_id,
                turn_id
            }
        );
        assert_eq!(input, "original request");
        assert_eq!(adapter.rejected_input.as_deref(), Some("newer draft"));
        assert!(matches!(
            adapter.composer_autosave.status(),
            ComposerAutosaveStatus::Pending { .. }
        ));
        adapter
            .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
            .unwrap();
        let saved = runtime.input_draft().unwrap().unwrap();
        assert_eq!(saved.version, submitted_version + 1);
        assert_eq!(saved.input, "newer draft");
        drop(adapter);
        drop(connection);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unconfirmed_reservation_cannot_report_a_previously_saved_composer_as_saved() {
        let (root, mut runtime) = idle_runtime("reservation-previously-saved");
        runtime
            .save_input_draft("original request".to_owned(), Vec::new())
            .unwrap();
        let connection = rusqlite::Connection::open(root.join("runtime.db")).unwrap();
        connection.execute_batch(
            "CREATE TABLE reservation_parent(id INTEGER PRIMARY KEY);
             CREATE TABLE reservation_child(id INTEGER REFERENCES reservation_parent(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER fail_reservation AFTER INSERT ON recovered_inputs
             WHEN NEW.input = 'original request'
             BEGIN INSERT INTO reservation_child VALUES (1); END;"
        ).unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.restore_input_draft(&runtime).unwrap();
        let version = adapter.composer_version;

        adapter
            .line_action(&mut runtime, b"/retry".to_vec())
            .unwrap();
        assert!(runtime.unconfirmed_input_reservation().is_some());
        assert_eq!(adapter.composer_version, version);
        adapter
            .draft_action(&mut runtime, DraftCommand::Save)
            .unwrap();
        assert!(matches!(
            adapter.composer_autosave.status(),
            ComposerAutosaveStatus::Failed {
                outcome_unknown: true,
                ..
            }
        ));
        adapter
            .draft_action(&mut runtime, DraftCommand::Cancel)
            .unwrap();
        assert!(matches!(
            adapter.composer_autosave.status(),
            ComposerAutosaveStatus::Pending { .. }
        ));
        adapter
            .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
            .unwrap();
        assert_eq!(
            runtime.input_draft().unwrap().unwrap().input,
            "original request"
        );
        drop(adapter);
        assert!(
            !String::from_utf8(diagnostics)
                .unwrap()
                .contains("Saved ordinary composer.")
        );
        drop(connection);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_edit_is_blocked_while_its_reservation_is_unconfirmed() {
        let (root, mut runtime) = idle_runtime("unconfirmed-recovery-edit");
        let ordinary_attachment =
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("ordinary.txt").unwrap());
        runtime
            .save_input_draft("ordinary composer".to_owned(), vec![ordinary_attachment])
            .unwrap();
        let original_composer = runtime.input_draft().unwrap();
        let missing =
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("missing.txt").unwrap());
        let crate::session::EnqueueInputOutcome::Recovered(original, _) = runtime
            .enqueue_interactive_follow_up("recovered input".to_owned(), vec![missing], false, None)
            .unwrap()
        else {
            panic!("the missing attachment must produce a rejected recovery item");
        };
        let other_missing = InputAttachmentSelection::whole_file(
            InputAttachmentPath::new("other-missing.txt").unwrap(),
        );
        let crate::session::EnqueueInputOutcome::Recovered(other, _) = runtime
            .enqueue_interactive_follow_up(
                "other recovered input".to_owned(),
                vec![other_missing],
                false,
                None,
            )
            .unwrap()
        else {
            panic!("the other missing attachment must also produce a recovery item");
        };
        let cursor = runtime.cursor();
        let connection = rusqlite::Connection::open(root.join("runtime.db")).unwrap();
        connection.execute_batch(
            "CREATE TABLE recovery_reserve_parent(id INTEGER PRIMARY KEY);
             CREATE TABLE recovery_reserve_child(id INTEGER REFERENCES recovery_reserve_parent(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER fail_recovery_reserve AFTER UPDATE OF submission_json ON recovered_inputs
             BEGIN INSERT INTO recovery_reserve_child VALUES (1); END;"
        ).unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.restore_input_draft(&runtime).unwrap();

        assert!(matches!(
            adapter
                .line_action(
                    &mut runtime,
                    format!("/draft send {}", original.recovery_id).into_bytes()
                )
                .unwrap(),
            OwnerAction::Ignore
        ));
        let frozen = runtime
            .unconfirmed_input_reservation()
            .expect("the original recovery submission must remain unconfirmed")
            .clone();
        assert!(matches!(
            &frozen.input.attempt,
            InputAttempt::StartTurn { .. }
        ));
        assert_eq!(
            frozen.source,
            Some(InputConsumption::Recovery {
                recovery_id: original.recovery_id.clone(),
                version: original.version,
            })
        );
        assert_eq!(runtime.input_draft().unwrap(), original_composer);

        assert!(matches!(
            adapter
                .line_action(
                    &mut runtime,
                    format!("/draft edit {}", original.recovery_id).into_bytes()
                )
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert!(
            adapter.recovery_edit.is_none(),
            "an unconfirmed reservation must not open its recovery editor"
        );
        assert_eq!(
            runtime
                .unconfirmed_input_reservation()
                .unwrap()
                .input
                .attempt,
            frozen.input.attempt
        );
        assert_eq!(runtime.input_draft().unwrap(), original_composer);
        assert_eq!(adapter.rejected_input.as_deref(), Some("ordinary composer"));
        assert_eq!(
            adapter.attachments,
            original_composer.as_ref().unwrap().attachments
        );

        assert!(matches!(
            adapter
                .line_action(
                    &mut runtime,
                    format!("/draft edit {}", other.recovery_id).into_bytes()
                )
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(
            adapter
                .recovery_edit
                .as_ref()
                .map(|edit| edit.recovery_id.as_str()),
            Some(other.recovery_id.as_str())
        );
        assert!(matches!(
            adapter
                .line_action(&mut runtime, b"/draft cancel".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert!(adapter.recovery_edit.is_none());
        assert_eq!(
            runtime
                .unconfirmed_input_reservation()
                .unwrap()
                .input
                .attempt,
            frozen.input.attempt
        );
        assert!(matches!(
            adapter
                .line_action(&mut runtime, b"/draft cancel".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert!(runtime.unconfirmed_input_reservation().is_none());
        assert_eq!(runtime.recovered_inputs(), &[original.clone(), other]);
        assert_eq!(runtime.input_draft().unwrap(), original_composer);
        assert_eq!(runtime.cursor(), cursor);
        drop(adapter);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        let marker = format!("Cannot edit recovered {}:", original.recovery_id);
        let (_, edit_error) = diagnostics
            .split_once(&marker)
            .expect("the editor must explain why this recovery item is unavailable");
        assert!(edit_error.contains(&frozen.reason), "{diagnostics}");
        assert!(
            edit_error.contains("Use /retry to continue the original request or /draft cancel"),
            "{diagnostics}"
        );
        drop(connection);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unconfirmed_enqueue_retry_uses_original_queue_id_and_keeps_newer_composer() {
        let (root, mut runtime) = idle_runtime("reservation-retry-queue");
        runtime
            .start_turn_step(
                CommandId::new("reservation-queue-active-command").unwrap(),
                TurnId::new("reservation-queue-active-turn").unwrap(),
                "active task".to_owned(),
                Vec::new(),
            )
            .unwrap();
        let connection = rusqlite::Connection::open(root.join("runtime.db")).unwrap();
        connection.execute_batch(
            "CREATE TABLE reservation_parent(id INTEGER PRIMARY KEY);
             CREATE TABLE reservation_child(id INTEGER REFERENCES reservation_parent(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER fail_reservation AFTER INSERT ON recovered_inputs
             WHEN NEW.input = 'original follow-up'
             BEGIN INSERT INTO reservation_child VALUES (1); END;"
        ).unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.restore_input_draft(&runtime).unwrap();

        adapter
            .semantic_input(&mut runtime, "original follow-up".to_owned(), false)
            .unwrap();
        let submitted_version = adapter.composer_version;
        let InputAttempt::Enqueue { queue_id } = runtime
            .unconfirmed_input_reservation()
            .unwrap()
            .input
            .attempt
            .clone()
        else {
            panic!("the original queue identity must be retained");
        };
        adapter
            .semantic_input(&mut runtime, "newer draft".to_owned(), false)
            .unwrap();
        adapter
            .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
            .unwrap();
        assert!(matches!(
            adapter.composer_autosave.status(),
            ComposerAutosaveStatus::Failed { .. }
        ));
        connection
            .execute_batch("DROP TRIGGER fail_reservation;")
            .unwrap();
        assert!(matches!(
            adapter
                .line_action(&mut runtime, b"/retry".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        let queue = runtime.follow_up_queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].queue_id, queue_id);
        assert_eq!(queue[0].input, "original follow-up");
        assert_eq!(adapter.rejected_input.as_deref(), Some("newer draft"));
        assert!(matches!(
            adapter.composer_autosave.status(),
            ComposerAutosaveStatus::Pending { .. }
        ));
        adapter
            .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
            .unwrap();
        let saved = runtime.input_draft().unwrap().unwrap();
        assert_eq!(saved.version, submitted_version + 1);
        assert_eq!(saved.input, "newer draft");
        drop(adapter);
        drop(connection);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancel_unconfirmed_reservation_resumes_newer_composer_autosave() {
        for confirmed in [false, true] {
            let (root, mut runtime) = idle_runtime(if confirmed {
                "reservation-cancel-confirmed"
            } else {
                "reservation-cancel-absent"
            });
            let connection = rusqlite::Connection::open(root.join("runtime.db")).unwrap();
            connection.execute_batch(
                "CREATE TABLE reservation_parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE reservation_child(id INTEGER REFERENCES reservation_parent(id) DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER fail_reservation AFTER INSERT ON recovered_inputs
                 WHEN NEW.input = 'original request'
                 BEGIN INSERT INTO reservation_child VALUES (1); END;"
            ).unwrap();
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
            adapter.interactive = true;
            adapter.restore_input_draft(&runtime).unwrap();
            adapter
                .semantic_input(&mut runtime, "original request".to_owned(), false)
                .unwrap();
            let submitted_version = adapter.composer_version;
            let (input, source) = {
                let pending = runtime.unconfirmed_input_reservation().unwrap();
                (pending.input.clone(), pending.source.clone())
            };
            adapter
                .semantic_input(&mut runtime, "newer draft".to_owned(), false)
                .unwrap();
            adapter
                .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
                .unwrap();
            assert!(matches!(
                adapter.composer_autosave.status(),
                ComposerAutosaveStatus::Failed { .. }
            ));
            connection
                .execute_batch("DROP TRIGGER fail_reservation;")
                .unwrap();

            if confirmed {
                // Establish the other possible durable result with the same
                // frozen input and source through the production storage API.
                let mut journal = codepursuit_storage::SqliteRuntimeJournal::open(
                    root.join("runtime.db"),
                    runtime.projection().session_id().clone(),
                )
                .unwrap();
                let submission = codepursuit_storage::InputSubmission {
                    attempt: input.attempt.clone(),
                    source,
                    state: RecoveredInputState::Pending,
                    reason: None,
                    captured_attachments: Vec::new(),
                };
                journal.reserve_input(&input, &submission).unwrap();
            }

            adapter
                .line_action(&mut runtime, b"/draft cancel".to_vec())
                .unwrap();
            assert!(runtime.unconfirmed_input_reservation().is_none());
            assert!(matches!(
                adapter.composer_autosave.status(),
                ComposerAutosaveStatus::Pending { .. }
            ));
            adapter
                .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
                .unwrap();
            let saved = runtime.input_draft().unwrap().unwrap();
            assert_eq!(saved.version, submitted_version + 1);
            assert_eq!(saved.input, "newer draft");
            if confirmed {
                let recovered = runtime.recovered_inputs();
                assert_eq!(recovered.len(), 1);
                assert_eq!(recovered[0].attempt, input.attempt);
                assert_eq!(recovered[0].state, RecoveredInputState::Rejected);
                assert_eq!(recovered[0].input, "original request");
            } else {
                assert!(runtime.recovered_inputs().is_empty());
            }
            drop(adapter);
            drop(connection);
            drop(runtime);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn one_turn_reservation_releases_temporary_prompt_without_consuming_saved_composer() {
        let (root, mut runtime) = idle_runtime("one-turn-reservation-source-none");
        runtime
            .save_input_draft("saved composer".to_owned(), Vec::new())
            .unwrap();
        let saved = runtime.input_draft().unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.one_turn = true;
        adapter.restore_input_draft(&runtime).unwrap();

        let action = adapter
            .semantic_input(&mut runtime, "one-turn request".to_owned(), false)
            .unwrap();
        assert!(matches!(
            action,
            OwnerAction::InteractiveCommand {
                source: Some(InputConsumption::Pending { .. }),
                ..
            }
        ));
        assert!(adapter.rejected_input.is_none());
        assert!(adapter.attachments.is_empty());
        assert_eq!(runtime.input_draft().unwrap(), saved);
        drop(adapter);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn noninteractive_and_one_turn_never_autosave_their_attachments() {
        for one_turn in [false, true] {
            let (root, mut runtime) = idle_runtime(if one_turn {
                "autosave-one-turn"
            } else {
                "autosave-noninteractive"
            });
            runtime
                .save_input_draft("existing draft".to_owned(), Vec::new())
                .unwrap();
            let original = runtime.input_draft().unwrap();
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
            adapter.interactive = one_turn;
            adapter.one_turn = one_turn;
            adapter.restore_input_draft(&runtime).unwrap();
            adapter
                .attachment_action(
                    &mut runtime,
                    AttachmentCommand::Attach("new.txt".to_owned()),
                )
                .unwrap();
            adapter
                .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
                .unwrap();
            assert_eq!(runtime.input_draft().unwrap(), original);
            assert!(!adapter.autosave_tick_enabled.load(Ordering::Acquire));
            drop(adapter);
            drop(runtime);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn composer_autosave_preserves_the_open_recovery_edit() {
        let (root, mut runtime) = idle_runtime("autosave-recovery-edit");
        runtime
            .save_input_draft("ordinary".to_owned(), Vec::new())
            .unwrap();
        let missing =
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("missing.txt").unwrap());
        let crate::session::EnqueueInputOutcome::Recovered(recovered, _) = runtime
            .enqueue_interactive_follow_up(
                "recovery original".to_owned(),
                vec![missing],
                false,
                None,
            )
            .unwrap()
        else {
            panic!("the missing file should produce a recovery item");
        };
        let initial = InteractiveInputSnapshot {
            composer: runtime.input_draft().unwrap().unwrap(),
            recovery_edit: None,
            unsubmitted: None,
        };
        runtime.save_interactive_input_snapshot(&initial).unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.restore_input_draft(&runtime).unwrap();
        adapter
            .attachment_action(
                &mut runtime,
                AttachmentCommand::Attach("ordinary.txt".to_owned()),
            )
            .unwrap();
        adapter
            .draft_action(
                &mut runtime,
                DraftCommand::Edit(recovered.recovery_id.clone()),
            )
            .unwrap();
        adapter
            .line_action(&mut runtime, b"recovery replacement".to_vec())
            .unwrap();
        let edit = adapter.recovery_edit.clone().unwrap();
        let canonical = runtime
            .resolve_recovered_input(&recovered.recovery_id)
            .unwrap()
            .clone();
        adapter
            .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
            .unwrap();
        assert_eq!(adapter.recovery_edit.as_ref(), Some(&edit));
        assert_eq!(
            runtime
                .resolve_recovered_input(&recovered.recovery_id)
                .unwrap(),
            &canonical
        );
        let journal = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
            root.join("runtime.db"),
            runtime.projection().session_id().clone(),
        )
        .unwrap();
        assert_eq!(journal.recovered_inputs().unwrap(), vec![canonical]);
        assert_eq!(runtime.input_draft().unwrap().unwrap().input, "ordinary");
        adapter
            .draft_action(&mut runtime, DraftCommand::Cancel)
            .unwrap();
        assert!(adapter.recovery_edit.is_none());
        drop(journal);
        drop(adapter);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_copy_autosave_preserves_a_durable_rejection_and_tracks_real_changes() {
        let (root, mut runtime) = idle_runtime("recovery-copy-durable-base");
        runtime
            .save_input_draft("ordinary".to_owned(), Vec::new())
            .unwrap();
        let missing =
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("missing.txt").unwrap());
        let crate::session::EnqueueInputOutcome::Recovered(recovered, _) = runtime
            .enqueue_interactive_follow_up(
                "original recovered input".to_owned(),
                vec![missing],
                false,
                None,
            )
            .unwrap()
        else {
            panic!("the missing file should produce a recovery item");
        };
        let journal = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
            root.join("runtime.db"),
            runtime.projection().session_id().clone(),
        )
        .unwrap();
        assert_eq!(recovered.state, RecoveredInputState::Rejected);
        assert_eq!(journal.recovered_inputs().unwrap(), vec![recovered.clone()]);
        let submission = journal
            .input_submission(&recovered.recovery_id, recovered.version)
            .unwrap()
            .expect("the failed enqueue retains its submission binding");
        assert_eq!(submission.attempt, recovered.attempt);
        assert_eq!(submission.state, recovered.state);
        assert_eq!(submission.reason, recovered.reason);
        assert_eq!(submission.source, None);
        assert!(journal.recovery_edit().unwrap().is_none());
        drop(journal);

        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.restore_input_draft(&runtime).unwrap();
        adapter
            .attachment_action(
                &mut runtime,
                AttachmentCommand::Attach("ordinary.txt".to_owned()),
            )
            .unwrap();
        adapter
            .draft_action(
                &mut runtime,
                DraftCommand::Edit(recovered.recovery_id.clone()),
            )
            .unwrap();
        assert_eq!(adapter.recovery_edit.as_ref().unwrap().edit_version, 0);
        adapter
            .line_action(&mut runtime, b"original recovered input".to_vec())
            .unwrap();
        adapter
            .attachment_action(
                &mut runtime,
                AttachmentCommand::Attach("missing.txt".to_owned()),
            )
            .unwrap();
        assert_eq!(adapter.recovery_edit.as_ref().unwrap().edit_version, 0);

        let before_edit = Instant::now();
        adapter
            .line_action(&mut runtime, b"replacement recovered input".to_vec())
            .unwrap();
        adapter
            .attachment_action(
                &mut runtime,
                AttachmentCommand::Attach("note.txt".to_owned()),
            )
            .unwrap();
        adapter
            .attachment_action(
                &mut runtime,
                AttachmentCommand::Detach("not-selected.txt".to_owned()),
            )
            .unwrap();
        assert_eq!(adapter.recovery_edit.as_ref().unwrap().edit_version, 2);
        assert!(adapter.autosave_tick_enabled.load(Ordering::Acquire));
        adapter
            .save_recovery_if_due(&mut runtime, before_edit + Duration::from_millis(499))
            .unwrap();
        assert!(runtime.recovery_edit().unwrap().is_none());
        adapter
            .save_recovery_if_due(&mut runtime, Instant::now() + Duration::from_millis(500))
            .unwrap();
        let copy = runtime.recovery_edit().unwrap().unwrap();
        assert_eq!(copy.recovery_id, recovered.recovery_id);
        assert_eq!(copy.base_version, recovered.version);
        assert_eq!(copy.edit_version, 2);
        assert_eq!(copy.input, "replacement recovered input");
        assert_eq!(
            copy.attachments,
            vec![
                InputAttachmentSelection::whole_file(
                    InputAttachmentPath::new("missing.txt").unwrap()
                ),
                InputAttachmentSelection::whole_file(InputAttachmentPath::new("note.txt").unwrap()),
            ]
        );
        assert_eq!(
            runtime
                .resolve_recovered_input(&recovered.recovery_id)
                .unwrap(),
            &recovered
        );
        assert!(matches!(
            adapter.composer_autosave.status(),
            ComposerAutosaveStatus::Pending { .. }
        ));
        assert!(adapter.autosave_tick_enabled.load(Ordering::Acquire));
        adapter
            .save_composer_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
            .unwrap();
        assert!(!adapter.autosave_tick_enabled.load(Ordering::Acquire));
        let journal = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
            root.join("runtime.db"),
            runtime.projection().session_id().clone(),
        )
        .unwrap();
        assert_eq!(journal.recovered_inputs().unwrap(), vec![recovered.clone()]);
        assert_eq!(
            journal
                .input_submission(&recovered.recovery_id, recovered.version)
                .unwrap(),
            Some(submission)
        );
        assert_eq!(journal.recovery_edit().unwrap(), Some(copy));
        assert_eq!(journal.input_draft().unwrap().unwrap().input, "ordinary");
        drop(journal);
        drop(adapter);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_cancel_failure_pauses_new_edits_until_explicit_cancel() {
        let (root, mut runtime) = idle_runtime("recovery-copy-cancel-retry");
        let missing =
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("missing.txt").unwrap());
        let crate::session::EnqueueInputOutcome::Recovered(recovered, _) = runtime
            .enqueue_interactive_follow_up(
                "original recovered input".to_owned(),
                vec![missing],
                false,
                None,
            )
            .unwrap()
        else {
            panic!("the missing file should produce a recovery item");
        };
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.restore_input_draft(&runtime).unwrap();
        adapter
            .draft_action(
                &mut runtime,
                DraftCommand::Edit(recovered.recovery_id.clone()),
            )
            .unwrap();
        adapter
            .line_action(&mut runtime, b"first edit".to_vec())
            .unwrap();
        adapter
            .save_recovery_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
            .unwrap();
        let original_copy = runtime.recovery_edit().unwrap().unwrap();
        let connection = rusqlite::Connection::open(root.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_recovery_cancel BEFORE DELETE ON session_recovery_edits
                 BEGIN SELECT RAISE(ABORT, 'forced recovery cancel failure'); END;",
            )
            .unwrap();
        adapter
            .draft_action(&mut runtime, DraftCommand::Cancel)
            .unwrap();
        assert!(matches!(
            adapter.recovery_autosave.status(),
            ComposerAutosaveStatus::Failed { .. }
        ));
        connection
            .execute_batch("DROP TRIGGER fail_recovery_cancel;")
            .unwrap();
        adapter
            .line_action(&mut runtime, b"newer edit".to_vec())
            .unwrap();
        adapter
            .save_recovery_if_due(&mut runtime, Instant::now() + Duration::from_secs(10))
            .unwrap();
        assert_eq!(runtime.recovery_edit().unwrap(), Some(original_copy));
        assert_eq!(adapter.recovery_edit.as_ref().unwrap().input, "newer edit");
        adapter
            .draft_action(&mut runtime, DraftCommand::Cancel)
            .unwrap();
        assert!(adapter.recovery_edit.is_none());
        assert!(runtime.recovery_edit().unwrap().is_none());
        assert_eq!(
            runtime
                .resolve_recovered_input(&recovered.recovery_id)
                .unwrap(),
            &recovered
        );
        assert!(!adapter.autosave_tick_enabled.load(Ordering::Acquire));
        drop(connection);
        drop(adapter);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_copy_save_failure_pauses_until_explicit_save() {
        for unknown in [false, true] {
            let (root, mut runtime) = idle_runtime(if unknown {
                "recovery-copy-save-unknown"
            } else {
                "recovery-copy-save-failed"
            });
            let missing = InputAttachmentSelection::whole_file(
                InputAttachmentPath::new("missing.txt").unwrap(),
            );
            let crate::session::EnqueueInputOutcome::Recovered(recovered, _) = runtime
                .enqueue_interactive_follow_up("original".to_owned(), vec![missing], false, None)
                .unwrap()
            else {
                panic!("the missing file should produce a recovery item");
            };
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
            adapter.interactive = true;
            adapter.restore_input_draft(&runtime).unwrap();
            adapter
                .draft_action(
                    &mut runtime,
                    DraftCommand::Edit(recovered.recovery_id.clone()),
                )
                .unwrap();
            let connection = rusqlite::Connection::open(root.join("runtime.db")).unwrap();
            if unknown {
                connection
                    .execute_batch(
                        "CREATE TABLE recovery_parent(id INTEGER PRIMARY KEY);
                         CREATE TABLE recovery_child(id INTEGER REFERENCES recovery_parent(id) DEFERRABLE INITIALLY DEFERRED);
                         CREATE TRIGGER recovery_save_failure AFTER INSERT ON session_recovery_edits
                         BEGIN INSERT INTO recovery_child VALUES (1); END;",
                    )
                    .unwrap();
            } else {
                connection
                    .execute_batch(
                        "CREATE TRIGGER recovery_save_failure BEFORE INSERT ON session_recovery_edits
                         BEGIN SELECT RAISE(ABORT, 'forced recovery copy failure'); END;",
                    )
                    .unwrap();
            }
            adapter
                .line_action(&mut runtime, b"first edit".to_vec())
                .unwrap();
            adapter
                .save_recovery_if_due(&mut runtime, Instant::now() + Duration::from_secs(3))
                .unwrap();
            assert!(matches!(
                adapter.recovery_autosave.status(),
                ComposerAutosaveStatus::Failed { outcome_unknown, .. } if outcome_unknown == unknown
            ));
            connection
                .execute_batch("DROP TRIGGER recovery_save_failure;")
                .unwrap();
            adapter
                .line_action(&mut runtime, b"later edit".to_vec())
                .unwrap();
            adapter
                .save_recovery_if_due(&mut runtime, Instant::now() + Duration::from_secs(10))
                .unwrap();
            assert!(runtime.recovery_edit().unwrap().is_none());
            adapter
                .draft_action(&mut runtime, DraftCommand::Save)
                .unwrap();
            assert!(adapter.recovery_edit.is_none());
            assert_eq!(
                runtime
                    .resolve_recovered_input(&recovered.recovery_id)
                    .unwrap()
                    .input,
                "later edit"
            );
            drop(connection);
            drop(adapter);
            drop(runtime);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    fn queued_test_follow_up(
        runtime: &mut SessionRuntime,
        input: &str,
        attachments: Vec<InputAttachmentSelection>,
    ) -> QueuedInput {
        let crate::session::EnqueueInputOutcome::Queued(entry, _) = runtime
            .enqueue_interactive_follow_up(input.to_owned(), attachments, false, None)
            .unwrap()
        else {
            panic!("fixture input should enter the durable queue");
        };
        QueuedInput {
            queue_id: entry.queue_id,
            input: entry.input,
            attachments: entry.attachments,
            guidance: entry.guidance,
            blocked: false,
        }
    }

    #[test]
    fn compaction_capacity_problems_pause_the_follow_up_queue() {
        let (root, mut runtime) = idle_runtime("compaction-capacity-queue");
        let root_guard = ReviewTestRoot(root);
        let queued = queued_test_follow_up(&mut runtime, "continue later", Vec::new());
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.follow_ups.push_back(queued);

        for rejection in [
            codepursuit_core::ResponseRejection::ReplayCapacityExceeded {
                actual_bytes: 262_699,
                limit_bytes: 262_144,
            },
            codepursuit_core::ResponseRejection::AssistantTextCapacityExceeded {
                actual_bytes: 65_537,
                limit_bytes: 65_536,
            },
            codepursuit_core::ResponseRejection::ToolArgumentsCapacityExceeded {
                actual_bytes: 65_537,
                limit_bytes: 65_536,
            },
        ] {
            cli.queue_paused = false;
            let problem = crate::owner::session_problem(
                &crate::session::SessionRuntimeError::TurnCompaction(
                    codepursuit_core::RuntimeDriverError::ResponseRejected(rejection),
                ),
            );
            cli.problem(&mut runtime, &problem).unwrap();
            assert!(cli.queue_paused, "{}", problem.code);
            assert!(cli.queued_follow_up(&runtime).unwrap().is_none());
            assert_eq!(cli.follow_ups.len(), 1);
        }
        drop(cli);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(diagnostics.contains("Follow-ups paused"));
        assert!(
            diagnostics.contains("session.compaction_response_assistant_text_capacity_exceeded")
        );
        assert!(
            diagnostics.contains("session.compaction_response_tool_arguments_capacity_exceeded")
        );
        drop(runtime);
        drop(root_guard);
    }

    fn b06_pending_question_runtime(label: &str) -> (ReviewTestRoot, SessionRuntime) {
        use codepursuit_core::{ProviderEvent, ProviderTerminal, RuntimeProgress, RuntimeStep};

        let (root, mut runtime) = idle_runtime(label);
        let root = ReviewTestRoot(root);
        let RuntimeStep::ProviderDispatch { attempt_id, .. } = runtime
            .start_turn_step(
                CommandId::new("b06-question-start").unwrap(),
                TurnId::new("b06-question-turn").unwrap(),
                "ask before proceeding".to_owned(),
                Vec::new(),
            )
            .unwrap()
        else {
            panic!("question fixture must start a Provider request");
        };
        let tool_call_id = ToolCallId::new("b06-user-ask").unwrap();
        let arguments = r#"{"schema_version":1,"question":"What should I use?"}"#;
        let completion = vec![
            ProviderEvent::ToolCallStarted {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                name: crate::USER_ASK_OPERATION.to_owned(),
            },
            ProviderEvent::ToolArgumentsDelta {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                fragment: arguments.to_owned(),
            },
            ProviderEvent::ToolCallFinalized {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                arguments: arguments.to_owned(),
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: Vec::new(),
                tool_call_ids: vec![tool_call_id],
            },
            ProviderEvent::TransportEnded {
                attempt_id: attempt_id.clone(),
            },
            ProviderEvent::Terminal {
                attempt_id: attempt_id.clone(),
                terminal: ProviderTerminal::completed(),
            },
        ];
        assert!(matches!(
            runtime.complete_provider_step(attempt_id, Ok(completion)),
            Ok(RuntimeStep::Blocked(
                RuntimeProgress::UserInteractionPending { .. }
            ))
        ));
        (root, runtime)
    }

    fn b06_assert_answer(action: OwnerAction<()>, runtime: &SessionRuntime, expected: &str) {
        let question = runtime
            .product_view()
            .runtime
            .turn
            .unwrap()
            .pending_interaction
            .unwrap();
        let OwnerAction::Command {
            command:
                RuntimeCommand::UserResponse {
                    command_id: _,
                    expected_revision,
                    tool_call_id,
                    intent_digest,
                    answer,
                },
            cursor,
            ..
        } = action
        else {
            panic!("input must produce a UserResponse");
        };
        assert_eq!(answer.as_bytes(), expected.as_bytes());
        assert_eq!(tool_call_id, question.tool_call_id);
        assert_eq!(intent_digest.as_str(), question.intent_digest);
        assert_eq!(expected_revision, runtime.projection().revision());
        assert_eq!(cursor, runtime.cursor());
    }

    #[test]
    fn b06_question_line_preserves_shell_prefix_as_answer() {
        let (_root, mut runtime) = b06_pending_question_runtime("b06-line-shell");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());

        for (line, expected) in [("! echo keep  \n", "! echo keep  "), ("!  \r\n", "!  ")] {
            let action = adapter
                .line_action(&mut runtime, line.as_bytes().to_vec())
                .unwrap();
            b06_assert_answer(action, &runtime, expected);
            assert!(adapter.pending_local_shell.is_none());
            assert!(adapter.rejected_input.is_none());
        }
    }

    #[test]
    fn b06_question_prompt_preserves_shell_prefix_as_answer() {
        let (_root, mut runtime) = b06_pending_question_runtime("b06-prompt-shell");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());

        let action = adapter
            .semantic_input(&mut runtime, "! printf ready \t".to_owned(), false)
            .unwrap();
        b06_assert_answer(action, &runtime, "! printf ready \t");
        assert!(adapter.pending_local_shell.is_none());
        assert!(adapter.rejected_input.is_none());
    }

    #[test]
    fn b06_answer_command_preserves_known_commands_and_whitespace() {
        let (_root, mut runtime) = b06_pending_question_runtime("b06-line-answer");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());

        for (line, expected) in [
            ("/answer /interrupt\n", "/interrupt"),
            ("/answer /goal set objective\n", "/goal set objective"),
            ("/answer /steer keep going\n", "/steer keep going"),
            (
                "\t/answer   /answer /interrupt\r\t\r\n",
                "  /answer /interrupt\r\t",
            ),
            ("/answer  \n", " "),
            ("/answer\ttext\n", "/answer\ttext"),
        ] {
            let action = adapter
                .line_action(&mut runtime, line.as_bytes().to_vec())
                .unwrap();
            b06_assert_answer(action, &runtime, expected);
            assert!(adapter.pending_local_shell.is_none());
        }
    }

    #[test]
    fn b06_answer_command_at_prompt_is_unwrapped_once() {
        let (_root, mut runtime) = b06_pending_question_runtime("b06-prompt-answer");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());

        let action = adapter
            .semantic_input(&mut runtime, "/answer /answer /interrupt".to_owned(), false)
            .unwrap();
        b06_assert_answer(action, &runtime, "/answer /interrupt");
    }

    #[test]
    fn b06_answer_without_payload_reports_usage_and_keeps_question() {
        let (_root, mut runtime) = b06_pending_question_runtime("b06-empty-answer");
        let question = runtime
            .product_view()
            .runtime
            .turn
            .unwrap()
            .pending_interaction;
        let revision = runtime.projection().revision();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());

        for line in ["/answer", "/answer "] {
            assert!(matches!(
                adapter
                    .line_action(&mut runtime, line.as_bytes().to_vec())
                    .unwrap(),
                OwnerAction::Ignore
            ));
            assert_eq!(
                adapter
                    .view
                    .runtime
                    .turn
                    .as_ref()
                    .unwrap()
                    .pending_interaction,
                question
            );
            assert_eq!(runtime.projection().revision(), revision);
        }
        drop(adapter);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert_eq!(diagnostics.matches("Usage: /answer TEXT").count(), 2);
    }

    #[test]
    fn b06_answer_without_question_reports_unavailability() {
        let (root, runtime) = idle_runtime("b06-answer-without-question");
        let (_root, mut runtime) = (ReviewTestRoot(root), runtime);
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());

        for line in ["/answer", "/answer /interrupt"] {
            assert!(matches!(
                adapter
                    .line_action(&mut runtime, line.as_bytes().to_vec())
                    .unwrap(),
                OwnerAction::Ignore
            ));
            assert!(adapter.pending_submission.is_none());
            assert!(adapter.rejected_input.is_none());
        }
        drop(adapter);
        let diagnostics = String::from_utf8(diagnostics).unwrap().to_lowercase();
        assert!(diagnostics.contains("pending"), "{diagnostics}");
        assert!(diagnostics.contains("question"), "{diagnostics}");
    }

    #[test]
    fn b06_question_control_commands_still_dispatch() {
        let (_root, mut runtime) = b06_pending_question_runtime("b06-question-control");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());

        assert!(matches!(
            adapter
                .line_action(&mut runtime, b"/interrupt".to_vec())
                .unwrap(),
            OwnerAction::Command {
                command: RuntimeCommand::Interrupt { .. },
                ..
            }
        ));
    }

    #[test]
    fn b06_shell_still_dispatches_without_a_question() {
        let (root, runtime) = idle_runtime("b06-idle-shell");
        let (_root, mut runtime) = (ReviewTestRoot(root), runtime);
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());

        assert!(matches!(
            adapter.line_action(&mut runtime, b"! pwd".to_vec()).unwrap(),
            OwnerAction::LocalShell { command, .. } if command == "pwd"
        ));
        assert!(matches!(
            adapter
                .semantic_input(&mut runtime, "! printf ready".to_owned(), false)
                .unwrap(),
            OwnerAction::LocalShell { command, .. } if command == "printf ready"
        ));
    }

    #[test]
    fn local_shell_cli_line_and_prompt_inputs_bypass_the_user_queue() {
        let (root, mut runtime) = idle_runtime("local-shell-input-routing");
        let mut view = runtime.product_view();
        view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: TurnId::new("busy-turn").unwrap(),
            state: SnapshotTurnState::Active,
            pending_approvals: Vec::new(),
            pending_interaction: None,
        });
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, view);

        assert!(matches!(
            adapter.line_action(&mut runtime, b"! pwd".to_vec()).unwrap(),
            OwnerAction::LocalShell { command, .. } if command == "pwd"
        ));
        assert_eq!(adapter.rejected_input.as_deref(), Some("! pwd"));
        assert!(adapter.follow_ups.is_empty());

        assert!(matches!(
            adapter
                .semantic_input(&mut runtime, "! printf ready".to_owned(), false)
                .unwrap(),
            OwnerAction::LocalShell { command, .. } if command == "printf ready"
        ));
        assert!(adapter.follow_ups.is_empty());

        drop(adapter);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_required_cli_exit_shows_persisted_mcp_unknown_diagnostic() {
        let (root, runtime) = idle_runtime("mcp-unknown-terminal-detail");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let turn_id = TurnId::new("n10-diagnostic-cli:cli:turn:38").unwrap();
        let mut product_view = view(context(
            ModelAttemptId::new("mcp-unknown-attempt").unwrap(),
            ContextDispatchKindView::Turn,
            false,
        ));
        product_view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: turn_id.clone(),
            state: SnapshotTurnState::RecoveryRequired,
            pending_approvals: Vec::new(),
            pending_interaction: None,
        });

        let effect_id = codepursuit_protocol::EffectId::new("mcp-effect:diag-search").unwrap();
        let unknown_result = codepursuit_protocol::ToolResult::text(
            "MCP tool execution did not complete: remote MCP call outcome is unknown; manual recovery is required (response exceeded the local 1 MiB receive limit)",
            ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let tool = ToolView {
            turn_id: turn_id.clone(),
            attempt_id: ModelAttemptId::new("mcp-unknown-attempt").unwrap(),
            tool_call_id: ToolCallId::new("diag-search").unwrap(),
            intent_digest: "sha256:synthetic-mcp-unknown".to_owned(),
            principal_kind: ToolPrincipalKindView::Mcp,
            principal_id: "openai-docs".to_owned(),
            operation: "mcp.tools/call".to_owned(),
            arguments: r#"{"name":"search_openai_docs"}"#.to_owned(),
            resources: Vec::new(),
            egress_destinations: Vec::new(),
            effects: vec![crate::ToolEffectView {
                effect_id: effect_id.clone(),
                recovery: EffectRecoveryView::ManualRecovery,
            }],
            approval: None,
            state: ToolViewState::OutcomeUnknown,
            outcome: Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id: effect_id.clone(),
                    outcome: codepursuit_protocol::EffectOutcome::OutcomeUnknown,
                    result: Some(unknown_result),
                },
            )),
        };
        let mut sensitive_tool = tool.clone();
        sensitive_tool.tool_call_id = ToolCallId::new("sensitive-mcp-unknown").unwrap();
        let sensitive_effect_id =
            codepursuit_protocol::EffectId::new("sensitive-mcp-effect").unwrap();
        sensitive_tool.effects[0].effect_id = sensitive_effect_id.clone();
        sensitive_tool.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: sensitive_effect_id,
                outcome: codepursuit_protocol::EffectOutcome::OutcomeUnknown,
                result: Some(
                    codepursuit_protocol::ToolResult::text(
                        "sensitive-remote-bait",
                        ToolResultSensitivity::Sensitive,
                        codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
                    )
                    .unwrap(),
                ),
            },
        ));
        product_view.items = vec![tool, sensitive_tool]
            .into_iter()
            .enumerate()
            .map(|(index, tool)| ProductViewItem {
                ledger_index: index as u64,
                updated_at: index as u64,
                content: ProductViewContent::Tool(Box::new(tool)),
            })
            .collect();

        let mut adapter = adapter(&mut output, &mut diagnostics, product_view);
        let control = adapter.finish_or_prompt(&runtime).unwrap();

        assert!(matches!(control, OwnerControl::Exit));
        assert_eq!(adapter.exit, Some(RunExit::ActionRequired));
        drop(adapter);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();

        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(
            diagnostics.contains("with MCP server openai-docs before repeating it."),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("tool=diag-search operation=mcp.tools/call state=unknown"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("response exceeded the local 1 MiB receive limit"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("manual recovery is required"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("Sensitive output withheld"),
            "{diagnostics}"
        );
        assert!(
            !diagnostics.contains("sensitive-remote-bait"),
            "{diagnostics}"
        );
    }

    #[test]
    fn follow_up_attachments_are_captured_at_admission_and_stale_ranges_keep_the_draft() {
        {
            let (draft_root, mut draft_runtime) =
                idle_runtime("stale-range-follow-up-draft-reopen");
            std::fs::write(
                draft_root.join("notes.txt"),
                b"previewed excerpt\nother line\n",
            )
            .unwrap();
            let path = InputAttachmentPath::new("notes.txt").unwrap();
            let range = InputAttachmentLineRange::new(1, 1).unwrap();
            let preview =
                preview_attachment_lines(draft_runtime.workspace_handle().as_ref(), &path, range)
                    .unwrap();
            let stale_selection = InputAttachmentSelection::lines(path, range, preview.digest);
            std::fs::write(
                draft_root.join("notes.txt"),
                b"changed before admission\nother line\n",
            )
            .unwrap();
            assert!(matches!(
                draft_runtime
                    .start_turn_step(
                        CommandId::new("stale-range-follow-up-draft-start").unwrap(),
                        TurnId::new("stale-range-follow-up-draft-turn").unwrap(),
                        "active turn".to_owned(),
                        Vec::new(),
                    )
                    .unwrap(),
                codepursuit_core::RuntimeStep::ProviderDispatch { .. }
            ));
            let attempts_before = draft_runtime
                .projection()
                .current_turn()
                .unwrap()
                .attempts()
                .len();
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut adapter = adapter(&mut output, &mut diagnostics, draft_runtime.product_view());
            adapter.interactive = true;
            adapter.restore_input_draft(&draft_runtime).unwrap();
            adapter.attachments.push(stale_selection.clone());
            adapter.advance_composer_version();
            assert!(matches!(
                adapter
                    .semantic_input(
                        &mut draft_runtime,
                        "explain the selected lines".to_owned(),
                        false,
                    )
                    .unwrap(),
                OwnerAction::Ignore
            ));
            assert!(adapter.rejected_input.is_none());
            assert!(adapter.attachments.is_empty());
            assert_eq!(
                draft_runtime.recovered_inputs()[0].input,
                "explain the selected lines"
            );
            assert_eq!(
                draft_runtime.recovered_inputs()[0].attachments,
                vec![stale_selection.clone()]
            );
            assert!(adapter.follow_ups.is_empty());
            assert!(draft_runtime.follow_up_queue().unwrap().is_empty());
            adapter.save_input_draft(&mut draft_runtime).unwrap();
            drop(adapter);
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut restored =
                self::adapter(&mut output, &mut diagnostics, draft_runtime.product_view());
            restored.interactive = true;
            restored.restore_input_draft(&draft_runtime).unwrap();
            assert!(restored.rejected_input.is_none());
            assert!(restored.attachments.is_empty());
            assert!(restored.follow_ups.is_empty());
            restored.attachments.push(stale_selection.clone());
            restored.advance_composer_version();
            assert!(matches!(
                restored
                    .semantic_input(
                        &mut draft_runtime,
                        "use this replacement instead".to_owned(),
                        false,
                    )
                    .unwrap(),
                OwnerAction::Ignore
            ));
            assert!(restored.rejected_input.is_none());
            assert!(restored.attachments.is_empty());
            assert_eq!(draft_runtime.recovered_inputs().len(), 2);
            assert_eq!(
                draft_runtime.recovered_inputs()[1].input,
                "use this replacement instead"
            );
            assert_eq!(
                draft_runtime.recovered_inputs()[1].attachments,
                vec![stale_selection.clone()]
            );
            assert!(restored.follow_ups.is_empty());
            assert!(draft_runtime.follow_up_queue().unwrap().is_empty());
            restored.save_input_draft(&mut draft_runtime).unwrap();
            drop(restored);

            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut reopened =
                self::adapter(&mut output, &mut diagnostics, draft_runtime.product_view());
            reopened.interactive = true;
            reopened.restore_input_draft(&draft_runtime).unwrap();
            assert!(reopened.rejected_input.is_none());
            assert!(reopened.attachments.is_empty());
            assert_eq!(draft_runtime.recovered_inputs().len(), 2);
            assert!(reopened.follow_ups.is_empty());
            assert_eq!(
                draft_runtime
                    .projection()
                    .current_turn()
                    .unwrap()
                    .attempts()
                    .len(),
                attempts_before
            );
            assert!(draft_runtime.follow_up_queue().unwrap().is_empty());
            drop(reopened);
            drop(draft_runtime);
            std::fs::remove_dir_all(draft_root).unwrap();
        }

        let (root, mut runtime) = idle_runtime("queue-attachment-snapshot");
        std::fs::write(root.join("notes.txt"), b"previewed excerpt\nother line\n").unwrap();
        let path = InputAttachmentPath::new("notes.txt").unwrap();
        let range = InputAttachmentLineRange::new(1, 1).unwrap();
        let stale_preview =
            preview_attachment_lines(runtime.workspace_handle().as_ref(), &path, range).unwrap();
        let stale_selection =
            InputAttachmentSelection::lines(path.clone(), range, stale_preview.digest);

        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let view = ProductView::new(runtime.projection(), &[], runtime.cursor());
        let mut adapter = adapter(&mut output, &mut diagnostics, view);
        std::fs::write(
            root.join("notes.txt"),
            b"changed before admission\nother line\n",
        )
        .unwrap();
        let crate::session::EnqueueInputOutcome::Recovered(rejected, _) = runtime
            .enqueue_interactive_follow_up(
                "explain the selected lines".to_owned(),
                vec![stale_selection.clone()],
                false,
                None,
            )
            .unwrap()
        else {
            panic!("a stale range must remain a recovery item");
        };
        assert_eq!(rejected.input, "explain the selected lines");
        assert_eq!(rejected.attachments, vec![stale_selection]);
        assert!(runtime.follow_up_queue().unwrap().is_empty());

        const WHOLE: &[u8] = b"whole-file snapshot at admission\n";
        const RANGE_SOURCE: &[u8] = b"range snapshot at admission\nsecond line\n";
        const RANGE_SELECTED: &[u8] = b"range snapshot at admission\n";
        const SKILL: &[u8] = b"---\nname: queue-snapshot\ndescription: Keep the captured skill.\n---\nSkill snapshot at admission.\n";
        std::fs::write(root.join("whole.txt"), WHOLE).unwrap();
        std::fs::write(root.join("notes.txt"), RANGE_SOURCE).unwrap();
        let skill_path = root.join(".agents/skills/queue-snapshot/SKILL.md");
        std::fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
        std::fs::write(&skill_path, SKILL).unwrap();
        let preview =
            preview_attachment_lines(runtime.workspace_handle().as_ref(), &path, range).unwrap();
        assert_eq!(preview.bytes, RANGE_SELECTED);
        let selection = InputAttachmentSelection::lines(path.clone(), range, preview.digest);
        let attachments = vec![
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("whole.txt").unwrap()),
            selection,
        ];
        let queued = queued_test_follow_up(
            &mut runtime,
            "/skill queue-snapshot send the selected files",
            attachments.clone(),
        );
        let queue_id = queued.queue_id.clone();
        assert_eq!(queued.attachments, attachments);
        std::fs::write(root.join("whole.txt"), b"edited after admission\n").unwrap();
        std::fs::remove_file(root.join("notes.txt")).unwrap();
        std::fs::remove_file(&skill_path).unwrap();

        let action = adapter.start_queued_submission(&runtime, queued);
        let OwnerAction::QueuedStart {
            command:
                RuntimeCommand::StartTurn {
                    command_id,
                    turn_id,
                    ..
                },
            queue_id: action_queue_id,
            ..
        } = action
        else {
            panic!("paused follow-up should use the atomic queued-start action");
        };
        assert_eq!(action_queue_id, queue_id);
        let codepursuit_core::RuntimeStep::ProviderDispatch { request, .. } = runtime
            .start_queued_turn_step(command_id, turn_id, queue_id)
            .unwrap()
        else {
            panic!("the captured follow-up should prepare a provider request");
        };
        let context = match request {
            codepursuit_core::ProviderRequest::Start { context, .. }
            | codepursuit_core::ProviderRequest::Continue { context, .. } => context,
            codepursuit_core::ProviderRequest::NativeContinuation { .. } => {
                panic!("this fixture expects a compiled context request")
            }
        };
        let captured = context
            .fragments()
            .iter()
            .find_map(|fragment| match fragment.content() {
                codepursuit_core::ContextFragmentContent::UserInput { attachments, .. } => {
                    Some(attachments)
                }
                _ => None,
            })
            .expect("the provider request includes the queued attachments");
        assert_eq!(captured.len(), 3);
        assert_eq!(captured[0].bytes(), SKILL);
        assert_eq!(captured[1].bytes(), WHOLE);
        assert_eq!(captured[2].bytes(), RANGE_SELECTED);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn queue_item_controls_preserve_captures_and_recall_the_selected_draft() {
        let (root, mut runtime) = idle_runtime("queue-item-controls");
        let root = ReviewTestRoot(root);
        for name in ["first.txt", "middle.txt", "last.txt"] {
            std::fs::write(root.0.join(name), format!("captured {name}\n")).unwrap();
        }
        let attachment = |name: &str| {
            InputAttachmentSelection::whole_file(InputAttachmentPath::new(name).unwrap())
        };
        let first = runtime
            .enqueue_follow_up(
                "first item".to_owned(),
                vec![attachment("first.txt")],
                false,
            )
            .unwrap();
        let middle = runtime
            .enqueue_follow_up(
                "middle line\noriginal \u{1b}[31mtext".to_owned(),
                vec![attachment("middle.txt")],
                true,
            )
            .unwrap();
        let last = runtime
            .enqueue_follow_up("last item".to_owned(), vec![attachment("last.txt")], false)
            .unwrap();
        let old_attachment = attachment("old-draft.txt");
        runtime
            .save_input_draft("old draft".to_owned(), vec![old_attachment.clone()])
            .unwrap();
        let session_id = runtime.projection().session_id().clone();
        let cursor = runtime.cursor();
        let journal = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
            root.0.join("runtime.db"),
            session_id.clone(),
        )
        .unwrap();
        let original = journal.follow_up_queue().unwrap();
        assert_eq!(original.len(), 3);
        assert!(
            original
                .iter()
                .all(|item| !item.captured_attachments.is_empty())
        );
        drop(journal);
        drop(runtime);

        std::fs::remove_file(root.0.join("middle.txt")).unwrap();
        std::fs::remove_file(root.0.join("last.txt")).unwrap();
        let mut runtime = reopen_image_test_runtime(&root.0, session_id.clone());
        let journal = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
            root.0.join("runtime.db"),
            session_id.clone(),
        )
        .unwrap();
        assert_eq!(journal.follow_up_queue().unwrap(), original);
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.restore_input_draft(&runtime).unwrap();
        cli.sync_durable_queue(&runtime).unwrap();
        cli.queue_paused = true;
        let old_version = cli.composer_version;
        let run = |cli: &mut CliAdapter<'_>, runtime: &mut SessionRuntime, command: &str| {
            assert!(matches!(
                cli.action(CliInput::Line(format!("{command}\n").into_bytes()), runtime)
                    .unwrap(),
                OwnerAction::Ignore
            ));
        };

        run(&mut cli, &mut runtime, "/queue");
        run(
            &mut cli,
            &mut runtime,
            &format!("/queue show {}", middle.queue_id),
        );
        run(
            &mut cli,
            &mut runtime,
            &format!("/queue delete {}", middle.queue_id),
        );
        assert_eq!(cli.rejected_input.as_deref(), Some("old draft"));
        assert_eq!(cli.attachments, vec![old_attachment]);
        assert_eq!(cli.composer_version, old_version);
        assert!(cli.queue_paused);
        assert_eq!(
            journal.follow_up_queue().unwrap(),
            vec![original[0].clone(), original[2].clone()]
        );

        run(
            &mut cli,
            &mut runtime,
            &format!("/queue delete {}", middle.queue_id),
        );
        let prefix = &first.queue_id[..first.queue_id.len() - 1];
        run(&mut cli, &mut runtime, &format!("/queue delete {prefix}"));
        run(
            &mut cli,
            &mut runtime,
            &format!("/queue recall {}", last.queue_id),
        );
        assert_eq!(cli.rejected_input.as_deref(), Some("old draft"));
        assert_eq!(
            journal.follow_up_queue().unwrap(),
            vec![original[0].clone(), original[2].clone()]
        );

        run(&mut cli, &mut runtime, "/draft clear");
        run(
            &mut cli,
            &mut runtime,
            &format!("/queue recall {}", last.queue_id),
        );
        assert_eq!(cli.rejected_input.as_deref(), Some("last item"));
        assert_eq!(cli.attachments, vec![attachment("last.txt")]);
        assert!(cli.queue_paused);
        assert_eq!(
            journal.follow_up_queue().unwrap(),
            vec![original[0].clone()]
        );
        run(&mut cli, &mut runtime, "/draft save");
        assert_eq!(runtime.cursor(), cursor);
        assert!(runtime.projection().current_turn().is_none());
        drop(cli);
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(text.contains(&first.queue_id), "{text}");
        assert!(
            text.contains(&format!("{} [guidance] [saved]", middle.queue_id)),
            "{text}"
        );
        assert!(
            text.contains("middle line\noriginal \\u{001B}[31mtext"),
            "{text}"
        );
        assert!(!text.contains('\u{1b}'), "{text}");
        assert!(text.contains("attachment: middle.txt"), "{text}");
        assert!(
            text.contains(&format!("No queued item with ID {}", middle.queue_id)),
            "{text}"
        );
        assert!(
            text.contains(&format!("No queued item with ID {prefix}")),
            "{text}"
        );
        assert!(
            text.contains("Cannot recall over an unsent input"),
            "{text}"
        );
        drop(journal);
        drop(runtime);

        let reopened = reopen_image_test_runtime(&root.0, session_id);
        assert_eq!(reopened.cursor(), cursor);
        assert!(reopened.projection().current_turn().is_none());
        let saved = reopened.input_draft().unwrap().unwrap();
        assert_eq!(saved.input, "last item");
        assert_eq!(saved.attachments, vec![attachment("last.txt")]);
        let journal = codepursuit_storage::SqliteRuntimeJournal::open_read_only(
            root.0.join("runtime.db"),
            reopened.projection().session_id().clone(),
        )
        .unwrap();
        assert_eq!(
            journal.follow_up_queue().unwrap(),
            vec![original[0].clone()]
        );
        drop(journal);
        drop(reopened);
    }

    #[test]
    fn queue_item_delete_preserves_definite_failure_and_unknown_barrier() {
        let (root, mut runtime) = idle_runtime("queue-item-delete-failures");
        let root = ReviewTestRoot(root);
        let selected = queued_test_follow_up(&mut runtime, "selected", Vec::new());
        let other = queued_test_follow_up(&mut runtime, "other", Vec::new());
        let session_id = runtime.projection().session_id().clone();
        let original = runtime.follow_up_queue().unwrap();
        let connection = rusqlite::Connection::open(root.0.join("runtime.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_queue_delete BEFORE DELETE ON follow_up_queue
                 BEGIN SELECT RAISE(ABORT, 'forced queue delete failure'); END;",
            )
            .unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.restore_input_draft(&runtime).unwrap();
        cli.sync_durable_queue(&runtime).unwrap();
        cli.queue_paused = true;
        cli.rejected_input = Some("keep this draft".to_owned());
        let delete = format!("/queue delete {}", selected.queue_id);
        assert!(matches!(
            cli.action(CliInput::Line(delete.as_bytes().to_vec()), &mut runtime)
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(runtime.follow_up_queue().unwrap(), original);
        assert!(cli.queue_paused);
        assert!(!cli.follow_ups[0].blocked);
        assert_eq!(cli.rejected_input.as_deref(), Some("keep this draft"));

        connection
            .execute_batch(
                "DROP TRIGGER fail_queue_delete;
                 CREATE TABLE queue_delete_parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE queue_delete_child(id INTEGER REFERENCES queue_delete_parent(id) DEFERRABLE INITIALLY DEFERRED);
                 CREATE TRIGGER uncertain_queue_delete AFTER DELETE ON follow_up_queue
                 BEGIN INSERT INTO queue_delete_child VALUES (1); END;",
            )
            .unwrap();
        assert!(matches!(
            cli.action(CliInput::Line(delete.as_bytes().to_vec()), &mut runtime)
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert!(cli.follow_ups[0].blocked);
        assert!(cli.queue_paused);
        assert_eq!(cli.rejected_input.as_deref(), Some("keep this draft"));
        assert_eq!(runtime.follow_up_queue().unwrap(), original);
        connection
            .execute_batch("DROP TRIGGER uncertain_queue_delete;")
            .unwrap();
        assert!(matches!(
            cli.action(
                CliInput::Line(format!("/queue show {}", selected.queue_id).into_bytes()),
                &mut runtime,
            )
            .unwrap(),
            OwnerAction::Ignore
        ));
        assert!(cli.follow_ups[0].blocked);
        assert!(matches!(
            cli.action(CliInput::Line(delete.into_bytes()), &mut runtime)
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(runtime.follow_up_queue().unwrap(), original);
        assert_eq!(cli.follow_ups[1].queue_id, other.queue_id);
        assert!(cli.queue_paused);
        assert_eq!(cli.rejected_input.as_deref(), Some("keep this draft"));
        assert!(runtime.projection().current_turn().is_none());
        runtime.new_session().unwrap();
        cli.session_changed(&runtime, None).unwrap();
        runtime = runtime.prepare_session(session_id).unwrap();
        cli.session_changed(&runtime, None).unwrap();
        assert_eq!(runtime.follow_up_queue().unwrap(), original);
        assert!(!cli.follow_ups[0].blocked);
        assert!(cli.queue_paused);
        assert_eq!(cli.rejected_input.as_deref(), Some("keep this draft"));
        drop(cli);
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(text.contains("forced queue delete failure"), "{text}");
        assert!(text.contains("[unconfirmed]"), "{text}");
        assert!(text.contains("reopen the Session"), "{text}");
        assert!(!text.contains("Deleted queued item"), "{text}");
        drop(connection);
        drop(runtime);
    }

    #[test]
    fn queue_item_switch_reloads_committed_priority_after_lost_acknowledgement() {
        let (root, mut runtime) = idle_runtime("queue-switch-priority");
        let _root = ReviewTestRoot(root);
        let session_id = runtime.projection().session_id().clone();
        let first = queued_test_follow_up(&mut runtime, "first", Vec::new());
        let second = queued_test_follow_up(&mut runtime, "second", Vec::new());
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.sync_durable_queue(&runtime).unwrap();
        // The commit succeeded but the client still has the previous order.
        runtime.prioritize_follow_up(&second.queue_id).unwrap();
        for item in &mut cli.follow_ups {
            item.blocked = true;
        }
        runtime.new_session().unwrap();
        cli.session_changed(&runtime, None).unwrap();
        runtime = runtime.prepare_session(session_id).unwrap();
        cli.session_changed(&runtime, None).unwrap();
        assert!(cli.queue_paused);
        assert_eq!(cli.follow_ups[0].queue_id, second.queue_id);
        assert_eq!(cli.follow_ups[1].queue_id, first.queue_id);
        assert!(!cli.follow_ups.iter().any(|item| item.blocked));
        assert!(cli.queued_follow_up(&runtime).unwrap().is_none());
    }

    #[test]
    fn busy_queue_prioritizes_and_deletes_by_identity_without_promoting_guidance() {
        let (root, mut runtime) = idle_runtime("queue-busy-priority");
        let _root = ReviewTestRoot(root);
        let turn = TurnId::new("working").unwrap();
        let step = runtime
            .start_turn_step(
                CommandId::new("begin").unwrap(),
                turn.clone(),
                "work".into(),
                Vec::new(),
            )
            .unwrap();
        assert!(matches!(
            step,
            codepursuit_core::RuntimeStep::ProviderDispatch { .. }
        ));
        runtime
            .steer_turn_step(
                CommandId::new("pending-steer").unwrap(),
                turn,
                "check first".to_owned(),
            )
            .unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        let old = queued_test_follow_up(&mut runtime, "retract this", Vec::new());
        let other = queued_test_follow_up(&mut runtime, "keep this", Vec::new());
        let next = runtime
            .enqueue_follow_up("new constraint".to_owned(), Vec::new(), true)
            .unwrap();
        cli.sync_durable_queue(&runtime).unwrap();
        cli.queue_paused = true;
        let original = runtime.follow_up_queue().unwrap();
        let run =
            |cli: &mut CliAdapter<'_>, runtime: &mut SessionRuntime, action: &str, id: &str| {
                assert!(matches!(
                    cli.line_action(runtime, format!("/queue {action} {id}").into_bytes())
                        .unwrap(),
                    OwnerAction::Ignore
                ));
            };
        run(&mut cli, &mut runtime, "recall", &old.queue_id);
        assert_eq!(runtime.follow_up_queue().unwrap(), original);
        cli.follow_ups[1].blocked = true;
        run(&mut cli, &mut runtime, "first", &next.queue_id);
        assert_eq!(runtime.follow_up_queue().unwrap(), original);
        cli.follow_ups[1].blocked = false;
        run(&mut cli, &mut runtime, "first", &next.queue_id);
        run(&mut cli, &mut runtime, "delete", &old.queue_id);
        cli.sync_durable_queue(&runtime).unwrap();
        assert_eq!(cli.follow_ups.len(), 2);
        assert_eq!(cli.follow_ups[0].queue_id, next.queue_id);
        assert_eq!(cli.follow_ups[1].queue_id, other.queue_id);
        assert!(cli.follow_ups[0].guidance);
        assert!(cli.queue_paused);
        assert!(runtime.has_pending_turn_guidance());
        assert_eq!(
            runtime.follow_up_queue().unwrap(),
            vec![original[2].clone(), original[1].clone()]
        );
        run(&mut cli, &mut runtime, "delete", &other.queue_id);
        run(&mut cli, &mut runtime, "delete", &next.queue_id);
        assert!(cli.follow_ups.is_empty());
        assert!(!cli.queue_paused);
    }

    #[test]
    fn queue_legacy_recall_keeps_fifo_and_respects_pending_start() {
        let (root, mut runtime) = idle_runtime("queue-legacy-recall");
        let _root = ReviewTestRoot(root);
        let first = queued_test_follow_up(&mut runtime, "first", Vec::new());
        let second = queued_test_follow_up(&mut runtime, "second", Vec::new());
        let third = queued_test_follow_up(&mut runtime, "third", Vec::new());
        let original = runtime.follow_up_queue().unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.restore_input_draft(&runtime).unwrap();
        cli.sync_durable_queue(&runtime).unwrap();
        let delete_second = format!("/queue delete {}", second.queue_id);
        assert!(matches!(
            cli.action(
                CliInput::Line(delete_second.as_bytes().to_vec()),
                &mut runtime,
            )
            .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(runtime.follow_up_queue().unwrap(), original);
        cli.queue_paused = true;
        cli.pending_queued_start = Some(first.queue_id.clone());
        assert!(matches!(
            cli.action(
                CliInput::Line(delete_second.as_bytes().to_vec()),
                &mut runtime,
            )
            .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(runtime.follow_up_queue().unwrap(), original);
        assert!(cli.rejected_input.is_none());
        cli.pending_queued_start = None;
        assert!(matches!(
            cli.action(CliInput::Line(b"/queue recall".to_vec()), &mut runtime)
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(cli.rejected_input.as_deref(), Some("first"));
        assert_eq!(
            runtime.follow_up_queue().unwrap(),
            vec![original[1].clone(), original[2].clone()]
        );
        assert_eq!(cli.follow_ups[0].queue_id, second.queue_id);
        assert!(cli.queue_paused);
        assert!(
            runtime
                .recall_follow_up(&second.queue_id)
                .unwrap()
                .is_some()
        );
        assert!(matches!(
            cli.action(CliInput::Line(delete_second.into_bytes()), &mut runtime)
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(
            runtime.follow_up_queue().unwrap(),
            vec![original[2].clone()]
        );
        assert_eq!(cli.follow_ups[0].queue_id, third.queue_id);
        assert_eq!(cli.rejected_input.as_deref(), Some("first"));
        assert!(cli.queue_paused);
        assert!(runtime.projection().current_turn().is_none());
        drop(cli);
        drop(runtime);
    }

    #[test]
    fn uncertain_recall_stays_blocked_and_consumed_missing_is_not_restored() {
        let (root, mut runtime) = idle_runtime("unknown-recall-missing");
        std::fs::write(root.join("notes.txt"), b"selected excerpt\nother line\n").unwrap();
        let path = InputAttachmentPath::new("notes.txt").unwrap();
        let range = InputAttachmentLineRange::new(1, 1).unwrap();
        let preview =
            preview_attachment_lines(runtime.workspace_handle().as_ref(), &path, range).unwrap();
        let selection = InputAttachmentSelection::lines(path, range, preview.digest.clone());
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let view = ProductView::new(runtime.projection(), &[], runtime.cursor());
        let mut blocked_adapter = adapter(&mut output, &mut diagnostics, view);
        let queued = queued_test_follow_up(
            &mut runtime,
            "retain this selected excerpt",
            vec![selection.clone()],
        );
        blocked_adapter.follow_ups.push_back(queued);
        blocked_adapter.queue_paused = true;
        blocked_adapter.follow_ups.front_mut().unwrap().blocked = true;

        // A missing row does not by itself prove that a blocked operation may
        // be submitted again while the prior acknowledgement is unresolved.
        assert_eq!(runtime.clear_follow_up_queue().unwrap(), 1);
        blocked_adapter
            .recall_queued_follow_up(&mut runtime)
            .unwrap();
        assert!(runtime.follow_up_queue().unwrap().is_empty());
        assert_eq!(blocked_adapter.follow_ups.len(), 1);
        assert!(blocked_adapter.rejected_input.is_none());
        assert!(blocked_adapter.attachments.is_empty());
        assert_eq!(
            blocked_adapter.follow_ups[0].attachments[0].expected_digest(),
            Some(&preview.digest)
        );
        assert!(blocked_adapter.queue_paused);

        drop(blocked_adapter);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();

        let (root, mut runtime) = idle_runtime("consumed-recall-missing");
        std::fs::write(root.join("notes.txt"), b"selected excerpt\n").unwrap();
        let path = InputAttachmentPath::new("notes.txt").unwrap();
        let range = InputAttachmentLineRange::new(1, 1).unwrap();
        let preview =
            preview_attachment_lines(runtime.workspace_handle().as_ref(), &path, range).unwrap();
        let selection = InputAttachmentSelection::lines(path, range, preview.digest);
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let view = ProductView::new(runtime.projection(), &[], runtime.cursor());
        let mut adapter = adapter(&mut output, &mut diagnostics, view);
        let queued = queued_test_follow_up(&mut runtime, "already consumed input", vec![selection]);
        let queue_id = queued.queue_id.clone();
        adapter.follow_ups.push_back(queued);
        adapter.queue_paused = true;
        assert_eq!(
            runtime
                .recall_follow_up(&queue_id)
                .unwrap()
                .unwrap()
                .queue_id,
            queue_id
        );

        adapter.recall_queued_follow_up(&mut runtime).unwrap();
        assert!(adapter.follow_ups.is_empty());
        assert!(adapter.rejected_input.is_none());
        assert!(adapter.attachments.is_empty());
        assert!(!adapter.queue_paused);

        drop(adapter);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn configuration_fixture(
        label: &str,
    ) -> (
        ReviewTestRoot,
        crate::Product,
        LocalConfigDisplay,
        serde_json::Value,
    ) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-cli-config-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let root = ReviewTestRoot(root);
        let document = serde_json::json!({
            "schema_version": 2,
            "database_path": root.0.join("runtime.db"),
            "workspace_root": root.0,
            "session_id": "configured-id",
            "workspace_id": "configuration-workspace",
            "provider": {
                "kind": "custom", "origin": "http://127.0.0.1:1", "base_path": "/v1",
                "destination_fingerprint": "configuration-fixture", "api_revision": "fixture",
                "model": "loaded-model", "transport_options_fingerprint": "fixture",
                "api_surface": "chat_completions"
            },
            "builtin_policy": "read_only", "approval_policy": "deny",
            "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
        });
        let config = crate::ProductConfig::from_json(&document.to_string()).unwrap();
        let display = LocalConfigDisplay::from_config(
            root.0.join("config.json"),
            "explicit --config",
            root.0.clone(),
            &config,
        );
        std::fs::write(&display.config_path, document.to_string()).unwrap();
        let product =
            crate::Product::create_new(config, ProcessCancellation::default(), |_| {}).unwrap();
        (root, product, display, document)
    }

    fn configuration_cli_options(display: LocalConfigDisplay) -> CliOptions {
        CliOptions {
            prompt: None,
            attachments: Vec::new(),
            interactive: true,
            input_echoes_to_diagnostics: false,
            json: false,
            interactive_approval: false,
            local_config_display: Some(display),
        }
    }

    #[test]
    fn configuration_cli_keep_and_new_use_the_retained_preview() {
        let (_root, mut product, display, mut document) = configuration_fixture("retained");
        let (runtime, _, _) = product.parts_mut();
        let old_id = runtime.projection().session_id().clone();
        let old_descriptor = runtime.current_descriptor().clone();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.configuration_adoption = true;
        cli.local_config_display = Some(display.clone());
        document["provider"]["model"] = serde_json::json!("previewed-model");
        std::fs::write(&display.config_path, document.to_string()).unwrap();
        cli.line_action(runtime, b"/config preview".to_vec())
            .unwrap();
        assert!(cli.pending_configuration.is_some());
        cli.line_action(runtime, b"/config keep".to_vec()).unwrap();
        assert!(cli.pending_configuration.is_none());
        assert!(matches!(
            cli.line_action(runtime, b"/config new".to_vec()).unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(runtime.current_descriptor(), &old_descriptor);
        cli.line_action(runtime, b"/config preview".to_vec())
            .unwrap();
        std::fs::write(&display.config_path, "invalid JSON after preview").unwrap();
        assert!(matches!(
            cli.line_action(runtime, b"/config new".to_vec()).unwrap(),
            OwnerAction::ApplyConfiguration
        ));
        assert!(matches!(
            cli.prepare_configuration_change(runtime).unwrap(),
            OwnerControl::Exit
        ));
        let mut prepared = cli.prepared_configuration.take().unwrap();
        assert_eq!(prepared.display.loaded_model, "previewed-model");
        assert_eq!(
            prepared
                .product
                .parts_mut()
                .0
                .current_descriptor()
                .provider_target()
                .model()
                .as_str(),
            "previewed-model"
        );
        assert_eq!(runtime.projection().session_id(), &old_id);
        assert_eq!(runtime.current_descriptor(), &old_descriptor);
        drop(prepared);
        drop(cli);
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(
            text.contains(&format!(
                "Configuration preview discarded; continuing with Session {}",
                old_id.as_str()
            )),
            "{text}"
        );
        assert!(
            !text.contains("Configuration adopted"),
            "preparing alone cannot announce adoption"
        );
    }

    #[test]
    fn configuration_cli_failed_prepare_keeps_old_input_usable() {
        let (_root, mut product, display, mut document) = configuration_fixture("failed");
        let (runtime, _, _) = product.parts_mut();
        let old_descriptor = runtime.current_descriptor().clone();
        let old_id = runtime.projection().session_id().clone();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.configuration_adoption = true;
        cli.local_config_display = Some(display.clone());
        cli.restore_input_draft(runtime).unwrap();
        document["egress"]["expires_at_unix_ms"] = serde_json::json!(1);
        std::fs::write(&display.config_path, document.to_string()).unwrap();
        cli.line_action(runtime, b"/config preview".to_vec())
            .unwrap();
        assert!(matches!(
            cli.prepare_configuration_change(runtime).unwrap(),
            OwnerControl::Continue
        ));
        assert!(cli.prepared_configuration.is_none());
        assert!(cli.exit.is_none());
        assert_eq!(runtime.current_descriptor(), &old_descriptor);
        assert!(matches!(
            cli.line_action(runtime, b"ordinary old input".to_vec()).unwrap(),
            OwnerAction::InteractiveCommand { command: RuntimeCommand::StartTurn { input, .. }, .. }
                if input == "ordinary old input"
        ));
        drop(cli);
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(
            text.contains("Configuration preparation failed: product.egress_expired:"),
            "{text}"
        );
        assert!(
            text.contains(&format!("Current Session {} remains open", old_id.as_str())),
            "{text}"
        );
    }

    struct ConfigurationReader {
        input: io::Cursor<Vec<u8>>,
        reads: Arc<std::sync::Mutex<HashSet<thread::ThreadId>>>,
        consumed: Arc<AtomicU64>,
        closed: mpsc::Sender<()>,
    }

    impl io::Read for ConfigurationReader {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            io::Read::read(&mut self.input, bytes)
        }
    }

    impl BufRead for ConfigurationReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            self.reads.lock().unwrap().insert(thread::current().id());
            self.input.fill_buf()
        }
        fn consume(&mut self, amount: usize) {
            self.consumed.fetch_add(amount as u64, Ordering::Relaxed);
            self.input.consume(amount);
        }
    }

    impl Drop for ConfigurationReader {
        fn drop(&mut self) {
            let _ = self.closed.send(());
        }
    }

    #[test]
    fn configured_cli_keeps_one_reader_and_delivers_queued_lines_once() {
        let (_root, mut product, display, mut document) = configuration_fixture("single-pump");
        document["provider"]["model"] = serde_json::json!("next-model");
        std::fs::write(&display.config_path, document.to_string()).unwrap();
        let input = b"/config preview\n/config new\n/status\n/config preview\n/config new\n/status\n/exit\n";
        let reads = Arc::new(std::sync::Mutex::new(HashSet::new()));
        let consumed = Arc::new(AtomicU64::new(0));
        let (closed, closed_receiver) = mpsc::channel();
        let reader = ConfigurationReader {
            input: io::Cursor::new(input.to_vec()),
            reads: reads.clone(),
            consumed: consumed.clone(),
            closed,
        };
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adopted = 0;
        let exit = serve_configured_cli(
            &mut product,
            reader,
            &mut output,
            &mut diagnostics,
            configuration_cli_options(display),
            CliInvocation::Session,
            |disclosure, display| {
                adopted += 1;
                assert_eq!(disclosure.provider.model, "next-model");
                assert_eq!(display.loaded_model, "next-model");
            },
        )
        .unwrap();
        closed_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert_eq!(exit, RunExit::Success);
        assert_eq!(adopted, 2);
        assert_eq!(reads.lock().unwrap().len(), 1);
        assert_eq!(consumed.load(Ordering::Relaxed), input.len() as u64);
        let text = String::from_utf8(diagnostics).unwrap();
        assert_eq!(
            text.matches("Configuration adopted in new Session ")
                .count(),
            2,
            "{text}"
        );
        assert_eq!(
            text.matches("Usage snapshot: this /status request").count(),
            2,
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "Configuration adopted in new Session {}.",
                product.parts_mut().0.projection().session_id().as_str()
            )),
            "{text}"
        );
    }

    #[test]
    fn configured_cli_cleanup_failure_discards_prepared_product_and_reports_its_id() {
        let (root, mut product, display, _) = configuration_fixture("cleanup-failure");
        let (runtime, provider, _) = product.parts_mut();
        let old_id = runtime.projection().session_id().clone();
        runtime.set_goal("finish the old task", None).unwrap();
        rusqlite::Connection::open(root.0.join("runtime.db")).unwrap().execute_batch(
            "CREATE TRIGGER reject_configuration_cleanup BEFORE UPDATE OF status ON session_goals
             WHEN NEW.status = 'paused' BEGIN SELECT RAISE(ABORT, 'configuration cleanup failed'); END;"
        ).unwrap();
        let (sender, receiver) = mpsc::sync_channel(2);
        sender
            .send(OwnerEvent::Input(CliInput::Line(
                b"/config preview".to_vec(),
            )))
            .unwrap();
        sender
            .send(OwnerEvent::Input(CliInput::Line(b"/config new".to_vec())))
            .unwrap();
        let pump = CliInputPump {
            sender,
            receiver,
            activity_tick_enabled: Arc::new(AtomicBool::new(false)),
            autosave_tick_enabled: Arc::new(AtomicBool::new(false)),
        };
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let error = match serve_cli_on_pump(
            runtime,
            provider,
            &mut output,
            &mut diagnostics,
            CliStart {
                options: configuration_cli_options(display),
                configuration_adoption: true,
                invocation: CliInvocation::Run {
                    stdin_material: None,
                },
            },
            &pump,
        ) {
            Err(error) => error,
            Ok(_) => panic!("failed cleanup must not return a prepared Product"),
        };
        assert_eq!(runtime.projection().session_id(), &old_id);
        let message = error.to_string();
        assert!(
            message.contains("configuration cleanup failed"),
            "{message}"
        );
        assert!(
            message.contains("prepared Session ")
                && message.contains("was created but its configuration was not adopted"),
            "{message}"
        );
        assert!(
            !String::from_utf8(diagnostics)
                .unwrap()
                .contains("Configuration adopted")
        );
    }

    #[test]
    fn runtime_status_reports_local_config_and_current_descriptor_values() {
        let mut document: serde_json::Value =
            serde_json::from_str(include_str!("../examples/config.v2.json")).unwrap();
        document["provider"]["reasoning_effort"] = serde_json::json!("low");
        document["provider"]["account_profile"] = serde_json::json!("anonymous");
        document["response_language"] = serde_json::json!("zh");
        let config = crate::ProductConfig::from_json(&document.to_string()).unwrap();
        let root = std::env::temp_dir().join(format!(
            "codepursuit-cli-provenance-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let target = config.provider_target().with_model(
            codepursuit_core::ProviderModelIdentity::new("current-session-model").unwrap(),
        );
        let descriptor =
            codepursuit_storage::SessionDescriptor::new(target, r#"{"schema_version":1}"#)
                .unwrap()
                .with_reasoning_effort(Some("high".to_owned()))
                .with_response_language(Some("en".to_owned()));
        let mut runtime = SessionRuntime::create(
            root.join("runtime.db"),
            &root,
            config.session_id().clone(),
            config.workspace_id().clone(),
            &descriptor,
            crate::BuiltinToolPolicy::ReadOnly,
            crate::SessionApproval::Deny,
            crate::WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let config_file = root.join("private/config.json");
        std::fs::create_dir(root.join("private")).unwrap();
        std::fs::write(&config_file, r#"{"provider":{"model":"configured-model"}}"#).unwrap();
        let mut config_display = LocalConfigDisplay::from_config(
            root.join("private/config.json"),
            "explicit --config",
            root.clone(),
            &config,
        );
        config_display.loaded_model = "configured-model".to_owned();
        let render_status = |runtime: &SessionRuntime| {
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            {
                let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
                adapter.local_config_display = Some(config_display.clone());
                adapter.render_runtime_status(runtime).unwrap();
            }
            String::from_utf8(diagnostics).unwrap()
        };
        let status = render_status(&runtime);
        assert!(
            status.contains(&format!(
                "configuration path={} selected_by=explicit --config",
                root.join("private/config.json").display()
            )),
            "{status}"
        );
        assert!(
            status.contains(&format!("workspace={}", root.display())),
            "{status}"
        );
        assert!(
            status.contains("model=openai/current-session-model source=saved Session settings"),
            "{status}"
        );
        assert!(
            status.contains("native_reasoning_effort=high source=saved Session settings"),
            "{status}"
        );
        assert!(
            status.contains(
                "api_surface=responses api_revision=responses-v1 account_profile=profile: anonymous"
            ),
            "{status}"
        );
        assert!(
            status.contains("loaded configuration native_reasoning_effort=low"),
            "{status}"
        );
        assert!(status.contains("reply language=English (en)"), "{status}");
        assert!(
            status.contains("loaded configuration reply language=中文 (zh)"),
            "{status}"
        );
        assert!(status.contains("Use /effort"), "{status}");
        assert!(status.contains("Use /language"), "{status}");
        assert!(
            status.contains("loaded configuration model=configured-model"),
            "{status}"
        );
        assert!(
            status.contains("This Session uses its saved model"),
            "{status}"
        );
        assert!(status.contains("/model ID"), "{status}");
        assert!(
            status.contains("without changing the configuration"),
            "{status}"
        );
        assert!(!status.contains("source=config"), "{status}");

        let initial_session_id = runtime.projection().session_id().clone();
        runtime.new_session().unwrap();
        let new_session_id = runtime.projection().session_id().clone();
        assert_ne!(new_session_id, initial_session_id);
        let status = render_status(&runtime);
        assert!(
            status.contains("model=openai/current-session-model source=saved Session settings"),
            "{status}"
        );
        assert!(
            status.contains("loaded configuration model=configured-model"),
            "{status}"
        );
        assert!(
            status.contains("This Session uses its saved model"),
            "{status}"
        );
        assert!(
            status.contains("native_reasoning_effort=high source=saved Session settings"),
            "{status}"
        );
        assert!(
            status.contains("loaded configuration native_reasoning_effort=low"),
            "{status}"
        );
        assert!(status.contains("reply language=English (en)"), "{status}");
        assert!(
            status.contains("loaded configuration reply language=中文 (zh)"),
            "{status}"
        );

        let changed_config = r#"{"provider":{"model":"changed-on-disk"}}"#;
        std::fs::write(&config_file, changed_config).unwrap();
        let status = render_status(&runtime);
        assert!(
            status.contains("loaded configuration model=configured-model"),
            "{status}"
        );
        assert!(!status.contains("changed-on-disk"), "{status}");

        let mut provider = codepursuit_testkit::FixtureProvider::new(Vec::new());
        runtime
            .select_model_with_limits(
                &mut provider,
                codepursuit_core::ProviderModelIdentity::new("configured-model").unwrap(),
                Some(codepursuit_providers::NativeReasoningEffort::new("low").unwrap()),
                None,
                None,
                None,
                false,
            )
            .unwrap();
        runtime
            .select_language(crate::response_language::ResponseLanguage::Chinese)
            .unwrap();
        let status = render_status(&runtime);
        assert!(
            status.contains("model=openai/configured-model source=saved Session settings"),
            "{status}"
        );
        assert!(
            status.contains("loaded configuration model=configured-model"),
            "{status}"
        );
        assert!(
            !status.contains("This Session uses its saved model"),
            "{status}"
        );
        assert!(!status.contains("Use /effort"), "{status}");
        assert!(!status.contains("Use /language"), "{status}");
        assert!(
            status.contains("native_reasoning_effort=low source=saved Session settings"),
            "{status}"
        );
        assert!(status.contains("reply language=中文 (zh)"), "{status}");
        assert_eq!(
            std::fs::read_to_string(&config_file).unwrap(),
            changed_config
        );
        let saved = codepursuit_storage::SqliteRuntimeJournal::read_session_descriptor(
            root.join("runtime.db"),
            new_session_id,
        )
        .unwrap();
        assert_eq!(saved.provider_target().model().as_str(), "configured-model");
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn durable_queue_sync_uses_durable_items_and_keeps_unknown_barriers() {
        let (root, mut runtime) = idle_runtime("queue-order");
        runtime
            .enqueue_follow_up("saved later".to_owned(), Vec::new(), false)
            .unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(
            &mut output,
            &mut diagnostics,
            view(context(
                ModelAttemptId::new("cli-queue-order-attempt").unwrap(),
                ContextDispatchKindView::Turn,
                false,
            )),
        );
        adapter.follow_ups.push_back(QueuedInput {
            queue_id: "unknown-barrier".to_owned(),
            input: "unknown barrier".to_owned(),
            attachments: Vec::new(),
            guidance: false,
            blocked: true,
        });

        adapter.sync_durable_queue(&runtime).unwrap();

        assert_eq!(
            adapter
                .follow_ups
                .iter()
                .map(|item| item.input.as_str())
                .collect::<Vec<_>>(),
            ["unknown barrier", "saved later"]
        );
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_queued_send_keeps_snapshot_and_recommends_inspect_retry_before_recall() {
        let (root, mut runtime) = idle_runtime("queue-send-failure-guidance");
        std::fs::write(root.join("notes.txt"), b"captured selection\n").unwrap();
        let path = InputAttachmentPath::new("notes.txt").unwrap();
        let range = InputAttachmentLineRange::new(1, 1).unwrap();
        let preview =
            preview_attachment_lines(runtime.workspace_handle().as_ref(), &path, range).unwrap();
        let attachments = vec![InputAttachmentSelection::lines(
            path,
            range,
            preview.digest.clone(),
        )];
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(
            &mut output,
            &mut diagnostics,
            view(context(
                ModelAttemptId::new("cli-queue-send-failure-attempt").unwrap(),
                ContextDispatchKindView::Turn,
                false,
            )),
        );
        let queued =
            queued_test_follow_up(&mut runtime, "review this snapshot", attachments.clone());
        let queue_id = queued.queue_id.clone();
        adapter.sync_durable_queue(&runtime).unwrap();

        let action = adapter.start_queued_submission(&runtime, queued);
        assert!(matches!(action, OwnerAction::QueuedStart { .. }));
        adapter
            .problem(
                &mut runtime,
                &cli_problem("session.turn_start_failed", "simulated start failure"),
            )
            .unwrap();
        assert!(adapter.queue_paused);
        assert!(adapter.queued_follow_up(&runtime).unwrap().is_none());

        let retained = adapter
            .follow_ups
            .front()
            .expect("failed queue item is retained");
        assert_eq!(retained.queue_id, queue_id);
        assert_eq!(retained.input, "review this snapshot");
        assert_eq!(retained.attachments, attachments);
        assert_eq!(
            retained.attachments[0].expected_digest(),
            Some(&preview.digest)
        );
        drop(adapter);
        let guidance = String::from_utf8(diagnostics).unwrap();
        assert!(
            guidance.contains("captured attachments remain unchanged"),
            "{guidance}"
        );
        assert!(guidance.contains("/queue to inspect"), "{guidance}");
        assert!(guidance.contains("/queue send to retry"), "{guidance}");
        assert!(
            guidance.contains("/queue recall only if you want to edit"),
            "{guidance}"
        );
        assert!(!guidance.contains("repair stale attachments"), "{guidance}");

        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejected_guidance_is_admitted_to_the_durable_queue() {
        let (root, mut runtime) = idle_runtime("guidance-admission");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(
            &mut output,
            &mut diagnostics,
            view(context(
                ModelAttemptId::new("cli-guidance-admission-attempt").unwrap(),
                ContextDispatchKindView::Turn,
                false,
            )),
        );

        adapter
            .queue_guidance(&mut runtime, "returned guidance".to_owned())
            .unwrap();

        let queue = runtime.follow_up_queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].input, "returned guidance");
        assert!(queue[0].guidance);
        assert!(!adapter.follow_ups[0].queue_id.is_empty());
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn active_steer_at_recovery_capacity_keeps_one_edit_without_changing_composer() {
        let (root, mut runtime) = idle_runtime("active-steer-capacity");
        let original_attachment =
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("original.txt").unwrap());
        runtime
            .save_input_draft(
                "original composer".to_owned(),
                vec![original_attachment.clone()],
            )
            .unwrap();
        assert!(matches!(
            runtime
                .start_turn_step(
                    CommandId::new("active-steer-capacity-start").unwrap(),
                    TurnId::new("active-steer-capacity-turn").unwrap(),
                    "active task".to_owned(),
                    Vec::new(),
                )
                .unwrap(),
            codepursuit_core::RuntimeStep::ProviderDispatch { .. }
        ));
        let missing =
            InputAttachmentSelection::whole_file(InputAttachmentPath::new("missing.txt").unwrap());
        for index in 0..64 {
            assert!(matches!(
                runtime
                    .enqueue_interactive_follow_up(
                        format!("rejected old input {index}"),
                        vec![missing.clone()],
                        false,
                        None,
                    )
                    .unwrap(),
                crate::session::EnqueueInputOutcome::Recovered(_, _)
            ));
        }
        let oldest_id = runtime.recovered_inputs()[0].recovery_id.clone();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.restore_input_draft(&runtime).unwrap();
        assert!(matches!(
            adapter
                .line_action(&mut runtime, b"/steer B".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(adapter.unsubmitted.as_ref().unwrap().input, "B");
        assert_eq!(runtime.recovered_inputs().len(), 64);
        assert_eq!(adapter.rejected_input.as_deref(), Some("original composer"));
        assert_eq!(adapter.attachments, vec![original_attachment.clone()]);
        assert!(!runtime.has_pending_turn_guidance());

        adapter.line_action(&mut runtime, b"C".to_vec()).unwrap();
        assert_eq!(adapter.unsubmitted.as_ref().unwrap().input, "C");
        adapter
            .line_action(&mut runtime, b"/steer D".to_vec())
            .unwrap();
        assert_eq!(adapter.unsubmitted.as_ref().unwrap().input, "D");
        let candidate_id = adapter.unsubmitted.as_ref().unwrap().recovery_id.clone();
        adapter
            .line_action(&mut runtime, b"!literal".to_vec())
            .unwrap();
        assert_eq!(
            adapter.unsubmitted.as_ref().unwrap().recovery_id,
            candidate_id
        );
        assert_eq!(adapter.unsubmitted.as_ref().unwrap().input, "!literal");
        assert!(adapter.save_input_draft(&mut runtime).is_err());
        assert_eq!(adapter.unsubmitted.as_ref().unwrap().input, "!literal");
        assert_eq!(adapter.rejected_input.as_deref(), Some("original composer"));
        assert_eq!(adapter.attachments, vec![original_attachment.clone()]);

        adapter
            .line_action(
                &mut runtime,
                format!("/draft delete {oldest_id}").into_bytes(),
            )
            .unwrap();
        assert_eq!(runtime.recovered_inputs().len(), 63);
        assert_eq!(adapter.unsubmitted.as_ref().unwrap().input, "!literal");
        adapter
            .line_action(&mut runtime, b"/draft save".to_vec())
            .unwrap();
        assert!(adapter.unsubmitted.is_none());
        assert_eq!(runtime.recovered_inputs().len(), 64);
        assert_eq!(
            runtime
                .resolve_recovered_input(&candidate_id)
                .unwrap()
                .input,
            "!literal"
        );
        assert_eq!(
            runtime.input_draft().unwrap().unwrap().attachments,
            vec![original_attachment]
        );
        assert!(runtime.follow_up_queue().unwrap().is_empty());
        drop(adapter);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn idle_steer_feedback_describes_its_saved_paused_queue_entry() {
        let (root, mut runtime) = idle_runtime("idle-steer-queue-feedback");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let view = runtime.product_view();
        let mut adapter = adapter(&mut output, &mut diagnostics, view);

        assert!(matches!(
            adapter
                .line_action(&mut runtime, b"/steer review the current state".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        let queue = runtime.follow_up_queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].input, "review the current state");
        assert!(queue[0].guidance);
        drop(adapter);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(
            diagnostics.contains("Guidance saved in paused /queue"),
            "{diagnostics}"
        );
        assert!(
            !diagnostics.contains("There is no active ordinary Turn to steer"),
            "{diagnostics}"
        );

        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn steer_routed_to_paused_queue_does_not_dispatch_a_second_steer() {
        let (root, mut runtime) = idle_runtime("pending-guidance-queue-feedback");
        let turn_id = TurnId::new("pending-guidance-queue-turn").unwrap();
        assert!(matches!(
            runtime
                .start_turn_step(
                    CommandId::new("pending-guidance-queue-start").unwrap(),
                    turn_id.clone(),
                    "start an ordinary turn".to_owned(),
                    Vec::new(),
                )
                .unwrap(),
            codepursuit_core::RuntimeStep::ProviderDispatch { .. }
        ));
        runtime
            .steer_turn_step(
                CommandId::new("pending-guidance-queue-first-steer").unwrap(),
                turn_id,
                "first guidance is still pending".to_owned(),
            )
            .unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let view = runtime.product_view();
        let mut adapter = adapter(&mut output, &mut diagnostics, view);

        let action = adapter
            .line_action(&mut runtime, b"/steer keep this follow-up".to_vec())
            .unwrap();

        assert!(matches!(action, OwnerAction::Ignore));
        assert!(runtime.has_pending_turn_guidance());
        let queue = runtime.follow_up_queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].input, "keep this follow-up");
        assert!(queue[0].guidance);
        assert!(adapter.queue_paused);
        drop(adapter);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(
            diagnostics.contains("Guidance saved in paused /queue"),
            "{diagnostics}"
        );
        assert!(!diagnostics.contains("not accepted"), "{diagnostics}");

        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    pub(crate) fn integration_approval_text(runtime: &SessionRuntime) -> String {
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, runtime.product_view());
        cli.interactive = true;
        cli.interactive_approval = true;
        cli.prompt(runtime).unwrap();
        drop(cli);
        String::from_utf8(diagnostics).unwrap()
    }

    fn focus_approval(adapter: &mut CliAdapter<'_>, runtime: &mut SessionRuntime) -> String {
        assert!(matches!(
            adapter.line_action(runtime, b"/approval".to_vec()).unwrap(),
            OwnerAction::Ignore
        ));
        adapter
            .approval_focus
            .code
            .as_ref()
            .expect("approval code")
            .0
            .clone()
    }

    fn add_remote_approval(
        view: &mut ProductView,
        arguments: String,
    ) -> codepursuit_protocol::ApprovalId {
        let approval_id = codepursuit_protocol::ApprovalId::new("parent-approval").unwrap();
        let turn_id = TurnId::new("parent-current-turn").unwrap();
        let tool_call_id = ToolCallId::new("parent-current-call").unwrap();
        let intent_digest = "sha256:parent-current".to_owned();
        view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: turn_id.clone(),
            state: SnapshotTurnState::Active,
            pending_approvals: vec![crate::interface::ApprovalSnapshot {
                approval_id: approval_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent_digest.clone(),
            }],
            pending_interaction: None,
        });
        let egress_destinations = (1..=6)
            .map(|i| format!("https://region-{i}.example.test"))
            .collect::<Vec<_>>();
        let mut resources = egress_destinations
            .iter()
            .map(|url| format!("mcp:weather:{url}/mcp"))
            .collect::<Vec<_>>();
        resources.push("mcp-header-map-sha256:deadbeef".to_owned());
        view.items.push(ProductViewItem {
            ledger_index: 1,
            updated_at: 1,
            content: ProductViewContent::Tool(Box::new(ToolView {
                turn_id,
                attempt_id: ModelAttemptId::new("parent-attempt").unwrap(),
                tool_call_id,
                intent_digest,
                principal_kind: ToolPrincipalKindView::Mcp,
                principal_id: "weather".to_owned(),
                operation: "mcp.tools/call".to_owned(),
                arguments,
                resources,
                egress_destinations,
                effects: vec![crate::ToolEffectView {
                    effect_id: codepursuit_protocol::EffectId::new("remote-effect").unwrap(),
                    recovery: EffectRecoveryView::ManualRecovery,
                }],
                approval: Some(crate::ApprovalView {
                    approval_id: approval_id.clone(),
                    decision: None,
                    rejection_note: None,
                    permission_rule_id: None,
                }),
                state: ToolViewState::ApprovalPending,
                outcome: None,
            })),
        });
        approval_id
    }

    #[test]
    fn remote_mcp_approval_discloses_nested_arguments_and_every_destination_on_reentry() {
        let (root, mut runtime) = idle_runtime("mcp-reentry");
        let _root = ReviewTestRoot(root);
        let mut view = runtime.product_view();
        let arguments = serde_json::json!({
            "name": "lookup",
            "arguments": {"places": [{"city": "x".repeat(320) + "-终点", "units": "metric"}]}
        })
        .to_string();
        add_remote_approval(&mut view, arguments.clone());
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(&mut output, &mut diagnostics, view);
        cli.interactive = true;
        cli.interactive_approval = true;
        cli.prompt(&runtime).unwrap();
        let first = focus_approval(&mut cli, &mut runtime);
        assert!(matches!(
            cli.line_action(&mut runtime, b"/approval cancel".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_ne!(focus_approval(&mut cli, &mut runtime), first);
        drop(cli);
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(!text.contains("deadbeef"));
        assert!(!text.contains("mcp-header-map"));
        assert!(!text.contains("allow repeat"));
        let (initial, reviews) = text.split_once("Approval waiting.").unwrap();
        assert!(initial.contains(&arguments), "{initial}");
        assert!(initial.contains("remote MCP call"));
        assert!(initial.contains("server: weather"));
        assert!(initial.contains("grant scope: allow once"));
        let scope = initial
            .lines()
            .find(|line| line.contains("workspace scope:"))
            .unwrap();
        let egress = initial
            .lines()
            .find(|line| line.contains("egress destinations:"))
            .unwrap();
        for i in 1..=6 {
            assert!(scope.contains(&format!("mcp:weather:https://region-{i}.example.test/mcp")));
            assert!(egress.contains(&format!("https://region-{i}.example.test")));
        }
        let details = initial.split_once("Approval required\n").unwrap().1;
        let reviews = reviews.split("Approval code: ").collect::<Vec<_>>();
        assert_eq!(reviews.len(), 3);
        for review in &reviews[..2] {
            assert!(review.ends_with(details), "{review}");
        }
    }

    #[test]
    fn approval_focus_expires_on_cancel_reentry_and_target_change() {
        let (_root, mut runtime) =
            pending_host_review_runtime("focus-changes", "Review this invocation.");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.interactive_approval = true;
        adapter.initial_state(&runtime).unwrap();
        // Manual codes become available only after automatic review hands off.
        let crate::session::AutoReviewPreparation::Ready(request) = runtime.prepare_auto_review()
        else {
            panic!("the automatic reviewer must run first");
        };
        complete_invalid_review(&mut runtime, *request);
        adapter.state_changed(&runtime, runtime.cursor()).unwrap();
        let cancelled = focus_approval(&mut adapter, &mut runtime);
        for line in ["/approval cancel".to_owned(), format!("/{cancelled} allow")] {
            assert!(matches!(
                adapter
                    .action(CliInput::Line(line.into_bytes()), &mut runtime)
                    .unwrap(),
                OwnerAction::Ignore
            ));
            assert!(adapter.approval_focus.code.is_none());
        }
        let old = focus_approval(&mut adapter, &mut runtime);
        let new = focus_approval(&mut adapter, &mut runtime);
        assert_ne!(old, new);
        assert!(matches!(
            adapter
                .line_action(&mut runtime, format!("/{old} allow").into_bytes())
                .unwrap(),
            OwnerAction::Ignore
        ));
        let code = focus_approval(&mut adapter, &mut runtime);
        adapter
            .view
            .runtime
            .turn
            .as_mut()
            .unwrap()
            .pending_approvals[0]
            .approval_id = codepursuit_protocol::ApprovalId::new("next-approval").unwrap();
        assert!(matches!(
            adapter
                .line_action(&mut runtime, format!("/{code} allow").into_bytes())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert!(adapter.rejected_input.is_none());
        assert!(adapter.follow_ups.is_empty());
    }

    #[test]
    fn coding_child_replacement_requires_a_fresh_decision() {
        let (root, mut runtime) = idle_runtime("child-replacement");
        let _root = ReviewTestRoot(root);
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.restore_input_draft(&runtime).unwrap();
        let mut prompt = coding_child_approval(runtime.projection().session_id().clone());
        adapter
            .coding_child_prompt_changed(
                &runtime,
                CodingChildPromptUpdate::changed(Some(prompt.clone())),
            )
            .unwrap();
        let old = focus_approval(&mut adapter, &mut runtime);
        prompt.binding.child_revision = codepursuit_protocol::Revision(42);
        adapter
            .coding_child_prompt_changed(
                &runtime,
                CodingChildPromptUpdate::changed(Some(prompt.clone())),
            )
            .unwrap();
        assert!(adapter.approval_focus.code.is_none());
        for line in [
            format!("/{old} allow"),
            "allow".to_owned(),
            "继续输入".to_owned(),
        ] {
            assert!(matches!(
                adapter
                    .line_action(&mut runtime, line.into_bytes())
                    .unwrap(),
                OwnerAction::Ignore
            ));
        }
        assert_eq!(adapter.rejected_input.as_deref(), Some("allow\n继续输入"));
        let code = focus_approval(&mut adapter, &mut runtime);
        let line = format!("/{code} allow").into_bytes();
        assert!(matches!(
            adapter.line_action(&mut runtime, line.clone()).unwrap(),
            OwnerAction::CodingChildResponse { response }
                if response.decision == ApprovalDecision::AllowOnce && response.binding == prompt.binding
        ));
        assert!(matches!(
            adapter.line_action(&mut runtime, line).unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(adapter.rejected_input.as_deref(), Some("allow\n继续输入"));
        assert!(adapter.coding_child_response_pending);
    }

    fn focus_task_approval(
        adapter: &mut CliAdapter<'_>,
        runtime: &mut SessionRuntime,
        task_id: &str,
    ) -> String {
        assert!(matches!(
            adapter
                .action(
                    CliInput::Line(format!("/tasks approve {task_id}").into_bytes()),
                    runtime
                )
                .unwrap(),
            OwnerAction::Ignore
        ));
        adapter
            .approval_focus
            .code
            .as_ref()
            .expect("background approval code")
            .0
            .clone()
    }

    fn queue_task_approval(
        runtime: &mut SessionRuntime,
        task_id: &str,
        prompt: &CodingChildPrompt,
    ) {
        use crate::coding_tasks::{CodingTaskPrompt, CodingTaskPromptBinding};
        runtime.queue_background_coding_prompt_for_test(CodingTaskPrompt {
            binding: CodingTaskPromptBinding {
                task_id: task_id.to_owned(),
                child_attempt_id: ModelAttemptId::new("background-child-attempt").unwrap(),
                planned_effect_ids: vec![
                    codepursuit_protocol::EffectId::new("background-child-effect").unwrap(),
                ],
                child: prompt.binding.clone(),
            },
            prompt: prompt.clone(),
        });
    }

    #[test]
    fn background_approval_rejects_a_replayed_command_after_the_task_changes_requests() {
        let (root, mut runtime) = idle_runtime("background-approval-replay");
        let _root = ReviewTestRoot(root);
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        let task_id = "coding-task-0123456789abcdef01234567";
        let mut prompt = coding_child_approval(runtime.projection().session_id().clone());
        queue_task_approval(&mut runtime, task_id, &prompt);
        crate::owner::present_background_coding_prompt_updates(&mut runtime, &mut adapter).unwrap();
        let old = focus_task_approval(&mut adapter, &mut runtime, task_id);
        let replay = format!("/tasks approve {task_id} allow");
        prompt.binding.child_revision = codepursuit_protocol::Revision(4);
        prompt.binding.approval_id =
            codepursuit_protocol::ApprovalId::new("next-approval").unwrap();
        prompt.binding.child_tool_call_id = ToolCallId::new("next-call").unwrap();
        prompt.binding.child_intent_digest = IntentDigest::new("sha256:next").unwrap();
        prompt.managed_edit_preview = Some("second.md: replace contents".to_owned());
        queue_task_approval(&mut runtime, task_id, &prompt);
        crate::owner::present_background_coding_prompt_updates(&mut runtime, &mut adapter).unwrap();
        assert!(
            matches!(
                adapter
                    .action(CliInput::Line(replay.into_bytes()), &mut runtime)
                    .unwrap(),
                OwnerAction::Ignore
            ),
            "old text authorized the replacement request"
        );
        assert!(adapter.approval_focus.code.is_none());
        for line in [
            format!("/{old} allow"),
            format!("/tasks approve {task_id} deny: stale"),
        ] {
            assert!(matches!(
                adapter
                    .action(CliInput::Line(line.into_bytes()), &mut runtime)
                    .unwrap(),
                OwnerAction::Ignore
            ));
        }
        let cancelled = focus_task_approval(&mut adapter, &mut runtime, task_id);
        for line in ["/approval cancel".to_owned(), format!("/{cancelled} allow")] {
            assert!(matches!(
                adapter
                    .action(CliInput::Line(line.into_bytes()), &mut runtime)
                    .unwrap(),
                OwnerAction::Ignore
            ));
        }
        assert!(adapter.background_coding_submitted_responses.is_empty());
        let code = focus_task_approval(&mut adapter, &mut runtime, task_id);
        assert_ne!(code, old);
        assert_ne!(code, cancelled);
        let line = format!("/{code} allow").into_bytes();
        assert!(matches!(
            adapter.action(CliInput::Line(line.clone()), &mut runtime).unwrap(),
            OwnerAction::CodingChildResponse { response }
                if response.binding == prompt.binding && response.decision == ApprovalDecision::AllowOnce
        ));
        assert!(matches!(
            adapter.action(CliInput::Line(line), &mut runtime).unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(adapter.background_coding_submitted_responses.len(), 1);
        drop(adapter);
        let text = String::from_utf8(diagnostics).unwrap();
        let focused = text
            .split_once(&format!("Approval code: {code}"))
            .unwrap()
            .0
            .rsplit_once(&format!("Background coding task {task_id}"))
            .unwrap()
            .1;
        assert!(focused.contains("coding-child-test"));
        assert!(focused.contains("workspace:managed-write"));
        assert!(focused.contains("second.md: replace contents"));
        assert!(!focused.contains("notes.md"));
        assert!(!text.contains("allow edits"));
        assert!(!text.contains("allow repeat"));
    }

    #[test]
    fn background_approval_preserves_parent_input_and_routes_only_explicit_task() {
        let (root, mut runtime) = idle_runtime("background-approval-input");
        let _root = ReviewTestRoot(root);
        let task_id = "coding-task-0123456789abcdef01234567";
        let prompt = coding_child_approval(runtime.projection().session_id().clone());
        queue_task_approval(&mut runtime, task_id, &prompt);
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
        adapter.interactive = true;
        adapter.interactive_approval = true;
        crate::owner::present_background_coding_prompt_updates(&mut runtime, &mut adapter).unwrap();
        assert!(adapter.coding_child_prompt.is_none());

        let approval_id = add_remote_approval(
            &mut adapter.view,
            r#"{"name":"lookup","arguments":{}}"#.to_owned(),
        );
        assert!(matches!(
            adapter
                .line_action(&mut runtime, b"/approval".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert!(adapter.approval_focus.code.is_none());
        adapter.prompt(&runtime).unwrap();
        let task_code = focus_task_approval(&mut adapter, &mut runtime, task_id);
        let parent_code = focus_approval(&mut adapter, &mut runtime);
        assert_ne!(task_code, parent_code);
        assert!(matches!(
            adapter
                .line_action(&mut runtime, format!("/{task_code} allow").into_bytes())
                .unwrap(),
            OwnerAction::Ignore
        ));
        let code = focus_approval(&mut adapter, &mut runtime);
        assert!(matches!(
            adapter.line_action(&mut runtime, format!("/{code} allow").into_bytes()).unwrap(),
            OwnerAction::Command { command: RuntimeCommand::Approval { approval_id: actual, .. }, .. }
                if actual == approval_id
        ));
        adapter.view.runtime.turn = None;
        let interrupted = focus_task_approval(&mut adapter, &mut runtime, task_id);
        assert!(matches!(
            adapter.line_action(&mut runtime, b"ordinary parent input".to_vec()).unwrap(),
            OwnerAction::InteractiveCommand { command: RuntimeCommand::StartTurn { input, .. }, .. }
                if input == "ordinary parent input"
        ));
        assert!(matches!(
            adapter
                .line_action(&mut runtime, format!("/{interrupted} allow").into_bytes())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert!(matches!(
            adapter
                .tasks_action(&mut runtime, "/tasks approve coding-task-wrong")
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert!(adapter.background_coding_submitted_responses.is_empty());
        let code = focus_task_approval(&mut adapter, &mut runtime, task_id);
        let action = adapter
            .line_action(
                &mut runtime,
                format!("/{code} deny: fix this first").into_bytes(),
            )
            .unwrap();
        let OwnerAction::CodingChildResponse { response } = action else {
            panic!("the explicit task approval must route to the child");
        };
        assert_eq!(response.binding, prompt.binding);
        assert_eq!(response.decision, ApprovalDecision::Deny);
        assert_eq!(response.rejection_note.as_deref(), Some("fix this first"));
        assert_eq!(adapter.background_coding_submitted_responses.len(), 1);
        adapter
            .background_coding_prompt_changed(
                &runtime,
                task_id,
                CodingChildPromptUpdate::ResponseAccepted(response),
            )
            .unwrap();
        assert!(adapter.background_coding_submitted_responses.is_empty());
        drop(adapter);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(diagnostics.contains("response saved"), "{diagnostics}");
        drop(runtime);
    }

    #[test]
    fn coding_child_approval_keeps_binding_after_stale_and_rejects_duplicates() {
        let (root, mut runtime) = idle_runtime("coding-child-approval");
        let _root = ReviewTestRoot(root);
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(
            &mut output,
            &mut diagnostics,
            view(context(
                ModelAttemptId::new("cli-coding-child-approval-attempt").unwrap(),
                ContextDispatchKindView::Turn,
                false,
            )),
        );
        adapter.interactive = true;
        assert!(adapter.supports_coding_child_interactions());
        assert!(!adapter.interactive_approval);
        adapter.restore_input_draft(&runtime).unwrap();
        let mut prompt = coding_child_approval(runtime.projection().session_id().clone());
        prompt.binding.child_revision = codepursuit_protocol::Revision(3);
        prompt.binding.child_tool_call_id = ToolCallId::new("child-approval-call-current").unwrap();
        prompt.binding.child_intent_digest = IntentDigest::new("sha256:child-current").unwrap();
        let last_line = "final child write marker 终点\n";
        let mut preview = "managed write line\n".repeat(300);
        preview.push_str(&"x".repeat(6650 - preview.len() - last_line.len() - 1));
        preview.push('\n');
        preview.push_str(last_line);
        assert_eq!(preview.len(), 6650);
        prompt.managed_edit_preview = Some(preview.clone());
        let expected_binding = prompt.binding.clone();
        adapter
            .coding_child_prompt_changed(
                &runtime,
                CodingChildPromptUpdate::changed(Some(prompt.clone())),
            )
            .unwrap();
        let old_code = focus_approval(&mut adapter, &mut runtime);
        assert!(matches!(
            adapter
                .line_action(&mut runtime, b"allow".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert_eq!(adapter.rejected_input.as_deref(), Some("allow"));
        assert!(!adapter.coding_child_response_pending);
        let stale_code = focus_approval(&mut adapter, &mut runtime);
        assert_ne!(stale_code, old_code);
        adapter.coding_child_response_pending = true;
        adapter
            .coding_child_prompt_changed(&runtime, CodingChildPromptUpdate::StaleResponse)
            .unwrap();
        assert_eq!(adapter.coding_child_prompt.as_ref(), Some(&prompt));
        assert!(!adapter.coding_child_response_pending);

        assert!(matches!(
            adapter
                .line_action(&mut runtime, format!("/{stale_code} allow").into_bytes())
                .unwrap(),
            OwnerAction::Ignore
        ));
        let code = focus_approval(&mut adapter, &mut runtime);
        let action = adapter
            .line_action(
                &mut runtime,
                format!("/{code} deny: rerun after fixing auth").into_bytes(),
            )
            .unwrap();
        let OwnerAction::CodingChildResponse { response } = action else {
            panic!("coding-child approval was routed outside the child");
        };
        assert_eq!(response.binding, expected_binding);
        assert_eq!(response.decision, ApprovalDecision::Deny);
        assert_eq!(
            response.rejection_note.as_deref(),
            Some("rerun after fixing auth")
        );
        assert!(adapter.coding_child_response_pending);
        assert!(matches!(
            adapter
                .line_action(&mut runtime, b"allow edits".to_vec())
                .unwrap(),
            OwnerAction::Ignore
        ));
        assert!(adapter.coding_child_response_pending);
        let mut mismatched = response.as_ref().clone();
        mismatched.rejection_note = Some("different text".to_owned());
        adapter
            .coding_child_prompt_changed(
                &runtime,
                CodingChildPromptUpdate::ResponseAccepted(Box::new(mismatched.clone())),
            )
            .unwrap();
        assert!(adapter.coding_child_response_pending);
        assert!(adapter.coding_child_submitted_response.is_some());

        adapter
            .coding_child_prompt_changed(&runtime, CodingChildPromptUpdate::StaleResponse)
            .unwrap();
        assert!(!adapter.coding_child_response_pending);
        assert!(adapter.coding_child_submitted_response.is_none());
        adapter
            .coding_child_prompt_changed(
                &runtime,
                CodingChildPromptUpdate::ResponseAccepted(Box::new(mismatched)),
            )
            .unwrap();
        assert!(adapter.coding_child_submitted_response.is_none());

        let code = focus_approval(&mut adapter, &mut runtime);
        let retry = adapter
            .line_action(
                &mut runtime,
                format!("/{code} deny: rerun after fixing auth").into_bytes(),
            )
            .unwrap();
        let OwnerAction::CodingChildResponse { response: retry } = retry else {
            panic!("current coding-child approval could not be answered again");
        };
        adapter
            .coding_child_prompt_changed(
                &runtime,
                CodingChildPromptUpdate::ResponseAccepted(Box::new(retry.as_ref().clone())),
            )
            .unwrap();
        adapter
            .coding_child_prompt_changed(&runtime, CodingChildPromptUpdate::changed(None))
            .unwrap();
        assert!(runtime.projection().current_turn().is_none());
        drop(adapter);
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(diagnostics.contains("managed edit preview:"));
        assert!(
            diagnostics.contains(&preview),
            "the complete managed edit must be printed before approval"
        );
        assert!(diagnostics.contains("command arguments:"), "{diagnostics}");
        assert!(diagnostics.contains("argv: /bin/true"), "{diagnostics}");
        assert!(diagnostics.contains("cwd: ."), "{diagnostics}");
        assert!(diagnostics.contains("timeout: 2000 ms"), "{diagnostics}");
        let reviews = diagnostics.split("Approval code: ").collect::<Vec<_>>();
        assert_eq!(reviews.len(), 5);
        for review in &reviews[..4] {
            let focused = review
                .rsplit_once("Type /approval to decide")
                .map_or(*review, |(_, tail)| tail);
            assert!(focused.contains("Coding child coding-child-test"));
            assert!(focused.contains("operation: workspace.write"));
            assert!(focused.contains("resource: workspace:managed-write"));
            assert!(focused.contains("egress: none"));
            assert!(focused.contains("risk: managed Workspace modification"));
            assert!(focused.contains(&preview));
            assert!(focused.contains("argv: /bin/true\ncwd: .\ntimeout: 2000 ms"));
        }
        assert!(diagnostics.contains("deny: <text>"), "{diagnostics}");
        assert!(
            diagnostics.contains("A different response was saved"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("Child task response saved."),
            "{diagnostics}"
        );
        assert!(
            diagnostics
                .contains("The child approval response was not confirmed; it was not sent again."),
            "{diagnostics}"
        );
        assert!(
            diagnostics
                .contains("Unconfirmed rejection note (copy if needed):\nrerun after fixing auth"),
            "{diagnostics}"
        );
        drop(runtime);
    }

    #[test]
    fn cli_eof_closes_child_response_capability_without_waiting_for_prompt() {
        let (root, mut runtime) = idle_runtime("coding-child-eof");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(
            &mut output,
            &mut diagnostics,
            view(context(
                ModelAttemptId::new("cli-coding-child-eof-attempt").unwrap(),
                ContextDispatchKindView::Turn,
                false,
            )),
        );
        adapter.interactive = true;
        assert!(adapter.supports_coding_child_interactions());
        adapter.view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: TurnId::new("coding-child-running-turn").unwrap(),
            state: SnapshotTurnState::Active,
            pending_approvals: Vec::new(),
            pending_interaction: None,
        });

        let action = OwnerAdapter::action(&mut adapter, CliInput::End, &mut runtime).unwrap();

        assert!(matches!(action, OwnerAction::Ignore));
        assert!(!adapter.supports_coding_child_interactions());
        assert!(adapter.coding_child_prompt.is_none());
        assert!(adapter.input_closed);
        drop(adapter);
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn review_preflight_failure_restores_only_the_interactive_prompt() {
        let (root, runtime) = idle_runtime("review-preflight-prompt");
        let (_root, mut runtime) = (ReviewTestRoot(root), runtime);
        let problem = cli_problem(
            "review.preflight_failed",
            "Git merge-base found no common ancestor",
        );
        for one_turn in [false, true] {
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
            adapter.interactive = true;
            adapter.one_turn = one_turn;
            adapter.finish_or_prompt(&runtime).unwrap();
            let OwnerAction::DirectReview { request, .. } = adapter
                .action(
                    CliInput::Line(b"/review --branch topic --merge-base base-line".to_vec()),
                    &mut runtime,
                )
                .unwrap()
            else {
                panic!("expected a direct review");
            };
            adapter
                .review_preflight_started(&runtime, &request)
                .unwrap();
            adapter.problem(&mut runtime, &problem).unwrap();
            let control = adapter.review_finished_without_child(&runtime).unwrap();
            if one_turn {
                assert!(matches!(control, OwnerControl::Exit));
                assert_eq!(adapter.exit, Some(RunExit::Failed));
            } else {
                assert!(matches!(control, OwnerControl::Continue));
                assert_eq!(adapter.exit, None);
            }
            let diagnostics = std::str::from_utf8(&diagnostics).unwrap();
            let (before, after) = diagnostics.split_once(&problem.message).unwrap();
            assert_eq!(before.matches("You > ").count(), usize::from(!one_turn));
            assert_eq!(
                after.split_once(&problem.remediation).unwrap().1,
                if one_turn { "\n" } else { "\nYou > " }
            );
        }
    }

    #[test]
    fn cli_continuation_dispatches_selection_and_describes_per_call_limits() {
        let (root, runtime) = idle_runtime("review-continue-cli");
        let _root = ReviewTestRoot(root);
        let mut runtime = runtime;
        let child = format!("research-{}", "a".repeat(64));
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        {
            let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
            adapter.interactive = true;
            let command = format!("/review --continue {child} inspect remaining ranges");
            let OwnerAction::DirectReview { request, .. } = adapter
                .action(CliInput::Line(command.into_bytes()), &mut runtime)
                .unwrap()
            else {
                panic!("expected a direct review continuation");
            };
            assert!(matches!(
                &request.selection,
                crate::review::ReviewSelection::Continue { child_session_id, focus }
                    if child_session_id.as_str() == child && focus == "inspect remaining ranges"
            ));
            adapter
                .review_preflight_started(&runtime, &request)
                .unwrap();
        }
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(diagnostics.contains(&child), "{diagnostics}");
        assert!(diagnostics.contains("8 model requests"), "{diagnostics}");
        assert!(diagnostics.contains("120 seconds"), "{diagnostics}");
        assert!(!diagnostics.contains("Provider"), "{diagnostics}");
        assert!(!diagnostics.contains("Workspace"), "{diagnostics}");
        drop(runtime);
    }

    #[test]
    fn cli_recheck_dispatches_optional_focus_and_preflights_the_child() {
        let (root, runtime) = idle_runtime("review-recheck-cli");
        let _root = ReviewTestRoot(root);
        let mut runtime = runtime;
        let child = format!("research-{}", "c".repeat(64));
        for expected_focus in [None, Some("verify the fixes")] {
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            {
                let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
                adapter.interactive = true;
                let suffix = expected_focus.map_or(String::new(), |focus| format!(" {focus}"));
                let command = format!("/review --recheck {child}{suffix}");
                let OwnerAction::DirectReview { request, .. } = adapter
                    .action(CliInput::Line(command.into_bytes()), &mut runtime)
                    .unwrap()
                else {
                    panic!("expected a direct review recheck");
                };
                assert!(matches!(
                    &request.selection,
                    crate::review::ReviewSelection::Recheck { child_session_id, focus }
                        if child_session_id.as_str() == child && focus.as_deref() == expected_focus
                ));
                adapter
                    .review_preflight_started(&runtime, &request)
                    .unwrap();
            }
            let diagnostics = String::from_utf8(diagnostics).unwrap();
            assert!(
                diagnostics.contains("recheck local review child"),
                "{diagnostics}"
            );
            assert!(diagnostics.contains(&child), "{diagnostics}");
            assert!(diagnostics.contains("8 model requests"), "{diagnostics}");
            assert!(diagnostics.contains("120 seconds"), "{diagnostics}");
            assert!(diagnostics.contains("/interrupt"), "{diagnostics}");
        }
        drop(runtime);
    }

    #[test]
    fn cli_branch_status_dispatches_and_finishes_according_to_availability() {
        let (root, mut runtime) = idle_runtime("review-status-cli");
        let _root = ReviewTestRoot(root);
        let child = format!("research-{}", "a".repeat(64));
        for (one_turn, available) in [(false, true), (true, true), (true, false)] {
            let mut output = Vec::new();
            let mut diagnostics = Vec::new();
            {
                let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
                adapter.interactive = true;
                adapter.one_turn = one_turn;
                let command = format!("/review --status {child}");
                let OwnerAction::DirectReview { request, .. } = adapter
                    .action(CliInput::Line(command.into_bytes()), &mut runtime)
                    .unwrap()
                else {
                    panic!("expected a branch review status request");
                };
                assert!(matches!(
                    &request.selection,
                    crate::review::ReviewSelection::Status { child_session_id }
                        if child_session_id.as_str() == child
                ));
                adapter
                    .review_preflight_started(&runtime, &request)
                    .unwrap();
                assert!(adapter.review_preflight_active);
                let status = crate::review::BranchReviewStatus {
                    available,
                    lines: vec!["HEAD changed".to_owned(), "BASE unchanged".to_owned()],
                };
                adapter.review_branch_status(&runtime, &status).unwrap();
                assert!(!adapter.review_preflight_active);
                let control = adapter.review_finished_without_child(&runtime).unwrap();
                if one_turn {
                    assert!(matches!(control, OwnerControl::Exit));
                    assert_eq!(
                        adapter.exit,
                        Some(if available {
                            RunExit::Success
                        } else {
                            RunExit::Failed
                        })
                    );
                } else {
                    assert!(matches!(control, OwnerControl::Continue));
                    assert_eq!(adapter.exit, None);
                }
            }
            let diagnostics = String::from_utf8(diagnostics).unwrap();
            assert!(
                diagnostics.contains("locally; /interrupt cancels"),
                "{diagnostics}"
            );
            assert!(
                diagnostics.contains("HEAD changed\nBASE unchanged\n"),
                "{diagnostics}"
            );
            assert!(!diagnostics.contains("model"), "{diagnostics}");
            assert!(!diagnostics.contains("Provider"), "{diagnostics}");
            assert!(!diagnostics.contains("charges"), "{diagnostics}");
        }
        drop(runtime);
    }

    #[test]
    fn fresh_interactive_prompt_points_to_local_help_before_the_first_send() {
        let (root, runtime) = idle_runtime("fresh-cli-help");
        let _root = ReviewTestRoot(root);
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        {
            let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
            adapter.interactive = true;
            adapter.initial_state(&runtime).unwrap();
        }
        let text = String::from_utf8(diagnostics).unwrap();
        let (intro, _) = text.split_once("You > ").unwrap();
        for action in ["Enter", "/help ", "/help zh", "/help en"] {
            assert!(intro.contains(action), "{action} missing from {intro}");
        }
    }

    #[test]
    fn line_search_is_local_and_never_replaces_a_pending_answer() {
        let (_root, mut runtime) = b06_pending_question_runtime("cli-search-question");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let revision = runtime.projection().revision();
        {
            let mut ui = adapter(&mut output, &mut diagnostics, runtime.product_view());
            ui.interactive = true;
            for command in ["/search", "/search not-in-history-xyz\r\n"] {
                assert!(matches!(
                    ui.action(CliInput::Line(command.as_bytes().to_vec()), &mut runtime)
                        .unwrap(),
                    OwnerAction::Ignore
                ));
            }
            assert!(ui.answerable_question().is_some());
        }
        assert_eq!(runtime.projection().revision(), revision);
        assert!(output.is_empty());
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(
            text.contains("Usage: /search TEXT") && text.contains("No matches"),
            "{text}"
        );
        assert!(!text.contains("unknown_command"), "{text}");
    }

    #[test]
    fn local_quick_help_preserves_language_and_selection_restores_prompt() {
        let (root, runtime) = idle_runtime("reply-language-cli");
        let _root = ReviewTestRoot(root);
        let mut runtime = runtime;
        let original = runtime.response_language().unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        {
            let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
            adapter.interactive = true;
            for command in ["/help zh", "/help en"] {
                assert!(matches!(
                    adapter
                        .action(CliInput::Line(command.as_bytes().to_vec()), &mut runtime)
                        .unwrap(),
                    OwnerAction::Ignore
                ));
            }
            assert_eq!(runtime.response_language().unwrap(), original);
            for (command, code) in [
                ("/language　中文", "zh"),
                ("/language English", "en"),
                ("/language auto", "auto"),
            ] {
                let OwnerAction::SelectLanguage { language } = adapter
                    .action(CliInput::Line(command.as_bytes().to_vec()), &mut runtime)
                    .unwrap()
                else {
                    panic!("expected language selection for {command}");
                };
                assert_eq!(language.as_str(), code);
                runtime.select_language(language).unwrap();
                adapter.language_changed(&runtime).unwrap();
            }
        }
        let text = String::from_utf8(diagnostics).unwrap();
        assert!(
            text.contains("快速上手") && text.contains("Quick start"),
            "{text}"
        );
        for action in [
            "Ctrl+J",
            "/tasks output ID stderr",
            "/tasks stop ID",
            "/new",
            "/exit",
            "/interrupt",
            "/changes",
            "/resume",
        ] {
            assert_eq!(text.matches(action).count(), 2, "{action} in {text}");
        }
        assert_eq!(text.matches("You > ").count(), 5, "{text}");
    }

    #[test]
    fn cli_help_distinguishes_local_rechecks_from_historical_continuations() {
        let (root, runtime) = idle_runtime("review-help-cli");
        let _root = ReviewTestRoot(root);
        let mut runtime = runtime;
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        {
            let mut adapter = adapter(&mut output, &mut diagnostics, runtime.product_view());
            adapter.interactive = true;
            assert!(matches!(
                adapter
                    .action(CliInput::Line(b"/help".to_vec()), &mut runtime)
                    .unwrap(),
                OwnerAction::Ignore
            ));
        }
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(
            diagnostics.contains("/review --recheck CHILD_ID [FOCUS]"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("Recheck fixes in a local review"),
            "{diagnostics}"
        );
        assert!(diagnostics.contains("original paths"), "{diagnostics}");
        assert!(
            diagnostics.contains("--base keeps the pinned base"),
            "{diagnostics}"
        );
        assert!(
            diagnostics
                .contains("live Workspace reads are context; the index diff is the review target"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("Continue a commit or branch review"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("/review --continue <child-id>"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("/review --status CHILD_ID"),
            "{diagnostics}"
        );
        drop(runtime);
    }

    #[test]
    fn failed_review_preflight_returns_cli_interrupt_to_idle_handling() {
        let (root, mut runtime) = idle_runtime("failed");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(
            &mut output,
            &mut diagnostics,
            view(context(
                ModelAttemptId::new("cli-review-idle-attempt").unwrap(),
                ContextDispatchKindView::Turn,
                false,
            )),
        );
        adapter.review_preflight_active = true;
        assert!(matches!(
            OwnerAdapter::review_finished_without_child(&mut adapter, &runtime).unwrap(),
            OwnerControl::Continue
        ));
        assert!(!adapter.review_preflight_active);

        let action = adapter
            .action(CliInput::Line(b"/interrupt".to_vec()), &mut runtime)
            .unwrap();
        assert!(matches!(action, OwnerAction::Ignore));
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(
            diagnostics.contains("there is no active Turn to interrupt"),
            "{diagnostics}"
        );
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn compaction_summary_stays_out_of_cli_output_but_the_next_turn_is_visible() {
        let compaction_attempt = ModelAttemptId::new("cli-compaction-attempt").unwrap();
        let normal_attempt = ModelAttemptId::new("cli-normal-attempt").unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(
            &mut output,
            &mut diagnostics,
            view(context(
                compaction_attempt.clone(),
                ContextDispatchKindView::Compaction,
                true,
            )),
        );
        OwnerAdapter::live_signal(
            &mut adapter,
            ProviderLiveSignal::new(
                compaction_attempt.clone(),
                "INTERNAL COMPACTION SUMMARY".to_owned(),
                String::new(),
                Vec::new(),
            ),
            LiveSignalStats::default(),
        )
        .unwrap();

        // The last context remains a completed compaction until the next
        // Turn; a late snapshot must not turn its summary into an answer.
        adapter.view.last_context.as_mut().unwrap().active = false;
        OwnerAdapter::live_signal(
            &mut adapter,
            ProviderLiveSignal::new(
                compaction_attempt,
                "COMPLETED INTERNAL SUMMARY".to_owned(),
                String::new(),
                Vec::new(),
            ),
            LiveSignalStats::default(),
        )
        .unwrap();

        adapter.view.last_context = Some(context(
            normal_attempt.clone(),
            ContextDispatchKindView::Turn,
            true,
        ));
        OwnerAdapter::live_signal(
            &mut adapter,
            ProviderLiveSignal::new(
                normal_attempt,
                "normal answer".to_owned(),
                String::new(),
                Vec::new(),
            ),
            LiveSignalStats::default(),
        )
        .unwrap();
        drop(adapter);
        assert!(!String::from_utf8_lossy(&output).contains("INTERNAL COMPACTION SUMMARY"));
        assert!(!String::from_utf8_lossy(&output).contains("COMPLETED INTERNAL SUMMARY"));
        assert!(String::from_utf8_lossy(&diagnostics).contains("Working"));
        assert!(String::from_utf8_lossy(&output).contains("Agent > normal answer"));
    }

    #[test]
    fn reduced_motion_keeps_on_demand_status_without_live_output() {
        let id = ModelAttemptId::new("reduced-motion").unwrap();
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut cli = adapter(
            &mut output,
            &mut diagnostics,
            view(context(
                id.clone(),
                ContextDispatchKindView::Compaction,
                true,
            )),
        );
        cli.reduced_motion = true;
        cli.sync_provider_activity(Instant::now());
        assert!(!cli.activity_tick_enabled.load(Ordering::Acquire));
        assert!(cli.provider_activity_status_line(Instant::now()).is_some());

        cli.view.last_context = Some(context(id.clone(), ContextDispatchKindView::Turn, true));
        OwnerAdapter::live_signal(
            &mut cli,
            ProviderLiveSignal::new(id, "provisional".to_owned(), String::new(), Vec::new()),
            LiveSignalStats::default(),
        )
        .unwrap();
        assert!(cli.live_text.is_empty());
        drop(cli);
        assert!(output.is_empty());
        assert!(String::from_utf8_lossy(&diagnostics).contains("Working"));
    }

    #[test]
    fn provider_activity_tick_reports_stderr_only_and_ignores_merged_bytes() {
        let attempt_id = ModelAttemptId::new("cli-activity-attempt").unwrap();
        let started = Instant::now();
        let first_bytes = started + Duration::from_secs(3);
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let mut adapter = adapter(
            &mut output,
            &mut diagnostics,
            view(context(
                attempt_id.clone(),
                ContextDispatchKindView::Compaction,
                true,
            )),
        );
        adapter.sync_provider_activity(started);
        assert!(adapter.activity_tick_enabled.load(Ordering::Acquire));
        adapter.input_closed = true;
        adapter
            .provider_activity
            .as_mut()
            .unwrap()
            .observe_bytes(4096, first_bytes);
        adapter
            .provider_activity
            .as_mut()
            .unwrap()
            .observe_bytes(4096, first_bytes + Duration::from_secs(10));
        assert_eq!(
            adapter
                .provider_activity
                .as_ref()
                .unwrap()
                .last_byte_growth_at,
            Some(first_bytes)
        );

        adapter
            .activity_tick(started + Duration::from_secs(14))
            .unwrap();
        adapter
            .render_provider_activity_status(started + Duration::from_secs(14))
            .unwrap();
        adapter.live_line_open = true;
        adapter
            .activity_tick(started + Duration::from_secs(15))
            .unwrap();
        assert!(
            adapter
                .provider_activity
                .as_ref()
                .unwrap()
                .last_reported_at
                .is_none()
        );
        adapter.live_line_open = false;
        adapter
            .activity_tick(started + Duration::from_secs(15))
            .unwrap();
        let first_report = adapter.provider_activity.as_ref().unwrap().last_reported_at;
        assert_eq!(first_report, Some(started + Duration::from_secs(15)));

        adapter
            .provider_activity
            .as_mut()
            .unwrap()
            .observe_bytes(8192, started + Duration::from_secs(16));
        adapter
            .activity_tick(started + Duration::from_secs(29))
            .unwrap();
        assert_eq!(
            adapter.provider_activity.as_ref().unwrap().last_reported_at,
            first_report
        );
        adapter
            .activity_tick(started + Duration::from_secs(30))
            .unwrap();
        assert_eq!(
            adapter.provider_activity.as_ref().unwrap().last_reported_at,
            Some(started + Duration::from_secs(30))
        );

        OwnerAdapter::live_finished(&mut adapter, LiveSignalStats::default()).unwrap();
        assert!(!adapter.activity_tick_enabled.load(Ordering::Acquire));
        adapter
            .activity_tick(started + Duration::from_secs(60))
            .unwrap();
        OwnerAdapter::live_signal(
            &mut adapter,
            ProviderLiveSignal::new(attempt_id, String::new(), String::new(), Vec::new()),
            LiveSignalStats::default(),
        )
        .unwrap();
        assert!(adapter.provider_activity.is_none());
        drop(adapter);
        let statuses = String::from_utf8(diagnostics).unwrap();
        assert!(output.is_empty());
        assert!(statuses.contains("compacting context"));
        assert!(statuses.contains("request 15s"));
        assert!(statuses.contains("received 4096 bytes"));
        assert!(statuses.contains("received 8192 bytes"));
        assert!(statuses.contains("quiet 12s"));
        assert!(statuses.contains("quiet 14s"));
        assert_eq!(
            statuses
                .matches("Working · compacting context · request")
                .count(),
            2
        );
        assert!(statuses.contains("activity: compacting context · request 14s"));
    }
}

#[cfg(test)]
mod context_summary_render_tests {
    use super::*;
    use crate::ProviderUsageView;
    use codepursuit_protocol::ContextEpoch;

    #[test]
    fn cache_breakdown_renders_in_request_compaction_and_permission_review_usage() {
        let usage = ProviderUsageView {
            source: UsageSourceView::ProviderReported,
            finality: UsageFinalityView::Final,
            input_tokens: Some(23),
            output_tokens: Some(8),
            cache_creation_input_tokens: Some(2),
            cached_input_tokens: Some(4),
            reasoning_tokens: None,
            total_tokens: Some(31),
        };
        let mut request = Vec::new();
        render_latest_request_usage(&mut request, std::slice::from_ref(&usage)).unwrap();
        let request = String::from_utf8(request).unwrap();
        assert!(
            request.contains("cache_creation_input_tokens=2 cached_input_tokens=4"),
            "{request}"
        );
        let review = permission_review_usage(&usage);
        assert!(
            review.contains("cache creation 2, cache read 4"),
            "{review}"
        );

        let item = ProductViewItem {
            ledger_index: 1,
            updated_at: 1,
            content: ProductViewContent::ContextSummary {
                context_epoch: ContextEpoch(1),
                covered_ledger_entries: 1,
                text: "summary".to_owned(),
                usage: vec![usage],
                elapsed_millis: None,
                diagnostics: Vec::new(),
            },
        };
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        render_item(
            &mut output,
            &mut diagnostics,
            &item,
            None,
            None,
            None,
            false,
        )
        .unwrap();
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(
            diagnostics.contains("cache_creation_input_tokens=2 cached_input_tokens=4"),
            "{diagnostics}"
        );
    }

    #[test]
    fn summary_rendering_labels_provisional_local_usage_and_elapsed_time() {
        let item = ProductViewItem {
            ledger_index: 4,
            updated_at: 4,
            content: ProductViewContent::ContextSummary {
                context_epoch: ContextEpoch(2),
                covered_ledger_entries: 3,
                text: "kept the pending work".to_owned(),
                usage: vec![ProviderUsageView {
                    source: UsageSourceView::LocalEstimate,
                    finality: UsageFinalityView::Provisional,
                    input_tokens: Some(12),
                    output_tokens: None,
                    cache_creation_input_tokens: None,
                    cached_input_tokens: None,
                    reasoning_tokens: None,
                    total_tokens: Some(12),
                }],
                elapsed_millis: Some(19),
                diagnostics: vec![crate::ProviderDiagnosticView {
                    event_type: "anthropic.input_transformations.prefix_binding_mismatch"
                        .to_owned(),
                    disposition: crate::ProviderDiagnosticDispositionView::Informational,
                }, crate::ProviderDiagnosticView {
                    event_type: "provider.future\u{001b}]8;;https://example.invalid\u{0007}link\u{001b}]8;;\u{0007}"
                        .to_owned(),
                    disposition: crate::ProviderDiagnosticDispositionView::Informational,
                }, crate::ProviderDiagnosticView {
                    event_type: "anthropic.input_transformations.prefix_binding_mismatch"
                        .to_owned(),
                    disposition: crate::ProviderDiagnosticDispositionView::RejectedUnsafe,
                }],
            },
        };
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        render_item(
            &mut output,
            &mut diagnostics,
            &item,
            None,
            None,
            None,
            false,
        )
        .unwrap();
        let diagnostics = String::from_utf8(diagnostics).unwrap();
        assert!(
            diagnostics.contains("summary elapsed=19ms"),
            "{diagnostics}"
        );
        assert!(
            diagnostics.contains("summary usage source=local-estimate finality=provisional"),
            "{diagnostics}"
        );
        assert!(diagnostics.contains("input_tokens=12"), "{diagnostics}");
        assert!(
            diagnostics.contains(
                "summary diagnostic: Anthropic service dropped preserved thinking blocks (prefix_binding_mismatch)"
            ),
            "{diagnostics}"
        );
        assert!(diagnostics.contains("provider.future\\u{001B}]8;;https://example.invalid"));
        assert!(!diagnostics.contains('\u{001b}'));
        assert!(diagnostics.contains(
            "summary diagnostic: Provider diagnostic observed (anthropic.input_transformations.prefix_binding_mismatch)"
        ));
    }
}

#[cfg(test)]
mod approval_response_tests {
    use super::*;

    #[test]
    fn deny_response_keeps_reason_text_and_plain_responses_stay_unchanged() {
        assert_eq!(
            parse_approval_response("allow"),
            Some((ApprovalDecision::AllowOnce, None))
        );
        assert_eq!(
            parse_approval_response("deny"),
            Some((ApprovalDecision::Deny, None))
        );
        assert_eq!(
            parse_approval_response("deny: fix the auth check  "),
            Some((
                ApprovalDecision::Deny,
                Some("fix the auth check  ".to_owned())
            ))
        );
        assert_eq!(
            parse_approval_response("deny:   "),
            Some((ApprovalDecision::Deny, None))
        );
        assert_eq!(
            parse_approval_response("deny: "),
            Some((ApprovalDecision::Deny, None))
        );
        assert_eq!(parse_approval_response("no"), None);
    }
}
