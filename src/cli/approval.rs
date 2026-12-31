use super::*;
use crate::coding_child::CodingChildPromptBinding;
use crate::coding_tasks::CodingTaskPromptBinding;
use crate::interface::ApprovalSnapshot;
use codepursuit_protocol::Revision;
use std::io::Read;

#[derive(PartialEq, Eq)]
pub(super) enum Target {
    Parent {
        session: SessionId,
        turn: TurnId,
        revision: Revision,
        approval: ApprovalSnapshot,
    },
    Child(Box<CodingChildPromptBinding>),
    Task(Box<CodingTaskPromptBinding>),
}

#[derive(Default)]
pub(super) struct ApprovalFocus {
    shown: Option<Target>,
    pub(super) code: Option<(String, Target)>,
    issued: HashSet<u32>,
}

impl ApprovalFocus {
    pub(super) fn is_shown(&self, current: &Target) -> bool {
        self.shown.as_ref() == Some(current)
    }

    pub(super) fn clear(&mut self) {
        self.shown = None;
        self.code = None;
    }

    pub(super) fn clear_foreground(&mut self) {
        self.shown = None;
        if !matches!(self.code, Some((_, Target::Task(_)))) {
            self.code = None;
        }
    }

    pub(super) fn invalidate_task(&mut self, task_id: &str) {
        if matches!(&self.code, Some((_, Target::Task(task))) if task.task_id == task_id) {
            self.code = None;
        }
    }

    // A single terminal read may already contain both /approval and a reply.
    // Generate the prefix only after entry, and never reissue a cancelled code.
    fn new_code(&mut self) -> io::Result<String> {
        const COUNT: u32 = 1_000_000;
        if self.issued.len() == COUNT as usize {
            return Err(io::Error::other(
                "No unused approval codes remain. Reopen the CLI.",
            ));
        }
        let mut random = std::fs::File::open("/dev/urandom")?;
        loop {
            let mut bytes = [0; 4];
            random.read_exact(&mut bytes)?;
            let value = u32::from_ne_bytes(bytes) % COUNT;
            if self.issued.insert(value) {
                return Ok(format!("{value:06}"));
            }
        }
    }
}

pub(super) enum Command<'a> {
    Focus,
    Task(&'a str),
    Cancel,
    Decide(&'a str, &'a str),
    Usage,
}

pub(super) fn command(line: &str) -> Option<Command<'_>> {
    let command = line.strip_prefix('/')?;
    let (name, rest) = command.split_once(' ').unwrap_or((command, ""));
    if name == "approval" {
        return Some(match rest {
            "" => Command::Focus,
            "cancel" => Command::Cancel,
            _ => Command::Usage,
        });
    }
    // A stale decision must stay local even if another prompt now owns input.
    (name.len() == 6 && name.bytes().all(|b| b.is_ascii_digit()))
        .then_some(Command::Decide(name, rest))
}

impl CliAdapter<'_> {
    pub(super) fn parent_target(&self) -> Option<Target> {
        let turn = self.view.runtime.turn.as_ref()?;
        Some(Target::Parent {
            session: self.view.session_id.clone(),
            turn: turn.turn_id.clone(),
            revision: self.view.runtime.revision,
            approval: turn.pending_approvals.first()?.clone(),
        })
    }

    fn current_target(&self, runtime: &SessionRuntime) -> Option<Target> {
        if !self.interactive
            || self.json
            || self.input_closed
            || self.unsubmitted.is_some()
            || self.recovery_edit_active()
            || self.coding_child_response_pending
        {
            return None;
        }
        if let Some(prompt) = &self.coding_child_prompt {
            return (&prompt.binding.parent.parent_session_id == runtime.projection().session_id())
                .then(|| Target::Child(Box::new(prompt.binding.clone())));
        }
        if !self.interactive_approval
            || runtime.projection().revision() != self.view.runtime.revision
            || runtime.projection().session_id() != &self.view.session_id
            || self
                .view
                .permission_review
                .as_ref()
                .is_some_and(|review| review.status == crate::PermissionReviewStatusView::Pending)
        {
            return None;
        }
        self.parent_target()
    }

    pub(super) fn show_approval_entry(&mut self, target: Target) -> io::Result<()> {
        // Only queued input that predates this prompt needs explicit resumption.
        if !self.follow_ups.is_empty() {
            self.pause_queue()?;
        }
        write!(
            self.diagnostics,
            "{}",
            ui_text(
                "Approval waiting. Type /approval to decide. Ordinary text stays in your draft > ",
                "等待审批。输入 /approval 查看并决定，普通文字保留在草稿中 > "
            )
        )?;
        self.diagnostics.flush()?;
        self.approval_focus.shown = Some(target);
        self.approval_focus.code = None;
        Ok(())
    }

    pub(super) fn write_approval_details(
        &mut self,
        runtime: &SessionRuntime,
        target: &Target,
    ) -> io::Result<()> {
        if let Target::Task(task) = target {
            let current = runtime
                .background_coding_prompt_for_task(&task.task_id)
                .expect("the task prompt was just selected");
            writeln!(
                self.diagnostics,
                "Background coding task {} · child {}",
                single_line_terminal_text(&task.task_id),
                single_line_terminal_text(task.child.child_session_id.as_str()),
            )?;
            return write_child_details(self.diagnostics, &current.prompt);
        }
        let Target::Parent { turn, approval, .. } = target else {
            let prompt = self
                .coding_child_prompt
                .as_ref()
                .expect("the current child owns the prompt");
            writeln!(
                self.diagnostics,
                "Coding child {}",
                single_line_terminal_text(prompt.binding.child_session_id.as_str())
            )?;
            return write_child_details(self.diagnostics, prompt);
        };
        let tool = self
            .view
            .items
            .iter()
            .filter_map(|item| tool_for_turn(item, turn))
            .find(|tool| {
                tool.tool_call_id == approval.tool_call_id
                    && tool.intent_digest == approval.intent_digest
                    && tool
                        .approval
                        .as_ref()
                        .is_some_and(|record| record.approval_id == approval.approval_id)
            })
            .expect("pending approval has a canonical Tool intent");
        writeln!(
            self.diagnostics,
            "  {} {} · {}",
            ui_text("action:", "操作"),
            terminal_text(crate::tool_output::operation_label(tool)),
            terminal_text(&crate::tool_output::approval_action_summary(tool))
        )?;
        if crate::tool_output::is_process(tool) {
            if let Some(scope) = self.view.requested_process_scope(&approval.approval_id) {
                writeln!(self.diagnostics, "  {scope}")?;
            }
            writeln!(
                self.diagnostics,
                "  {}",
                crate::view::process_scope_label(&tool.resources)
            )?;
        }
        writeln!(
            self.diagnostics,
            "  {} {}",
            ui_text("risk:", "风险"),
            crate::view::tool_risk_summary(tool)
        )?;
        let can_allow_turn_edits = runtime.can_allow_turn_edits();
        if tool.operation == codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1 {
            render_managed_edit_preview(&mut *self.diagnostics, runtime, tool)?;
        }
        write_approval_baseline_files(&mut *self.diagnostics, tool)?;
        let (network_label, network_scope) = approval_network_disclosure(
            &tool.operation,
            &tool.resources,
            &tool.egress_destinations,
        );
        if crate::tool_output::is_terminal_input(tool) {
            // The automatic notice precedes focus. Only /approval reveals the input.
            if self.approval_focus.is_shown(target) {
                let arguments: serde_json::Value = serde_json::from_str(&tool.arguments)
                    .expect("canonical terminal input is valid JSON");
                let chars = arguments["chars"]
                    .as_str()
                    .expect("process.task.write has exact input characters");
                writeln!(
                    self.diagnostics,
                    "  {} {chars:?}",
                    ui_text(
                        "exact input (escaped, no added newline):",
                        "完整输入（已转义，不自动换行）"
                    )
                )?;
            }
        } else {
            writeln!(
                self.diagnostics,
                "  {} {}",
                ui_text("workspace scope:", "工作区范围"),
                approval_workspace_scope(&tool.resources)
            )?;
        }
        if tool.operation == crate::research::RESEARCH_OPERATION {
            let scope = crate::view::research_approval_scope(tool);
            if let Some(web_urls) = &scope.web_urls {
                write_permission_values(&mut *self.diagnostics, "web URL", web_urls)?;
            }
            if !scope.mcp_search_sources.is_empty() {
                let sources = scope
                    .mcp_search_sources
                    .iter()
                    .map(crate::view::ResearchMcpApprovalSource::disclosure)
                    .collect::<Vec<_>>();
                write_permission_values(&mut *self.diagnostics, "MCP search source", &sources)?;
            }
        }
        writeln!(
            self.diagnostics,
            "  {} {}",
            ui_text("Workspace ID:", "工作区 ID"),
            terminal_text(runtime.workspace_handle().binding().workspace_id().as_str())
        )?;
        let can_allow_repeated_mcp_call = runtime.can_allow_repeated_mcp_call();
        if can_allow_repeated_mcp_call {
            write_permission_values(
                &mut *self.diagnostics,
                "exact resource",
                &visible_approval_resources(&tool.resources),
            )?;
        }
        writeln!(
            self.diagnostics,
            "  {}: {}",
            network_label,
            terminal_text(&network_scope)
        )?;
        writeln!(
            self.diagnostics,
            "  {} {}",
            ui_text("recovery:", "恢复方式"),
            tool.effects
                .iter()
                .map(|effect| recovery_label(effect.recovery))
                .collect::<Vec<_>>()
                .join(", ")
        )?;
        if matches!(
            tool.principal_kind,
            ToolPrincipalKindView::Mcp | ToolPrincipalKindView::Lsp
        ) {
            writeln!(
                self.diagnostics,
                "  server: {}",
                single_line_terminal_text(&tool.principal_id)
            )?;
        }
        if matches!(
            tool.principal_kind,
            ToolPrincipalKindView::Mcp | ToolPrincipalKindView::Lsp
        ) || crate::tool_output::is_process(tool)
        {
            writeln!(
                self.diagnostics,
                "  exact arguments: {}",
                terminal_text(&crate::tool_output::display_arguments(tool))
            )?;
        }
        if tool.principal_kind == ToolPrincipalKindView::RuntimeSubagent {
            // Normalized child intents also carry private configuration and captured inputs.
            let arguments: serde_json::Value =
                serde_json::from_str(&tool.arguments).expect("canonical child arguments are JSON");
            for key in ["task", "acceptance", "child_session_id", "background"] {
                if let Some(value) = arguments.get(key) {
                    writeln!(
                        self.diagnostics,
                        "  {key}: {}",
                        terminal_text(&value.to_string())
                    )?;
                }
            }
        }
        if can_allow_turn_edits {
            writeln!(
                self.diagnostics,
                "  {}",
                ui_text(
                    "grant scope: allow workspace file creation, editing, deletion, and moves for this request",
                    "授权范围包括本次请求在工作区内创建、编辑、删除和移动文件。"
                )
            )?;
            writeln!(
                self.diagnostics,
                "  {}",
                ui_text(
                    "`allow edits` applies only to this request. Each command still needs approval.",
                    "allow edits 只限本次请求，执行命令仍要逐次审批。"
                )
            )?;
        } else if can_allow_repeated_mcp_call {
            writeln!(
                self.diagnostics,
                "  {}",
                ui_text(
                    "repeated-call rule: identical local stdio MCP arguments and scope only; lasts until this Session closes",
                    "只允许参数和范围相同的本地 stdio MCP 调用，授权到本次会话关闭为止。"
                )
            )?;
            writeln!(
                self.diagnostics,
                "  {}",
                ui_text(
                    "repeats are separate calls and may have side effects",
                    "每次调用单独执行，都可能产生副作用。"
                )
            )?;
        } else {
            writeln!(
                self.diagnostics,
                "  {}",
                ui_text(
                    "grant scope: allow once for this exact immutable intent",
                    "仅允许执行一次已核对的操作。"
                )
            )?;
        }
        Ok(())
    }

    pub(super) fn approval_action(
        &mut self,
        runtime: &SessionRuntime,
        command: Command<'_>,
    ) -> io::Result<OwnerAction<()>> {
        let active = self.approval_focus.code.take();
        let task_id = match (&command, &active) {
            (Command::Task(id), _) => Some(*id),
            (Command::Decide(..) | Command::Cancel, Some((_, Target::Task(task)))) => {
                Some(task.task_id.as_str())
            }
            _ => None,
        };
        let target = if let Some(task_id) = task_id {
            if self
                .background_coding_submitted_responses
                .contains_key(task_id)
            {
                writeln!(
                    self.diagnostics,
                    "Task {} is waiting for the previous response to be saved.",
                    single_line_terminal_text(task_id)
                )?;
                self.diagnostics.flush()?;
                return Ok(OwnerAction::Ignore);
            }
            let Some(task) = runtime
                .background_coding_prompt_for_task(task_id)
                .filter(|task| {
                    self.supports_coding_child_interactions()
                        && task.binding.child.parent.parent_session_id
                            == *runtime.projection().session_id()
                        && task.binding.child == task.prompt.binding
                })
            else {
                writeln!(
                    self.diagnostics,
                    "No pending coding approval for task {}.",
                    single_line_terminal_text(task_id)
                )?;
                self.diagnostics.flush()?;
                return Ok(OwnerAction::Ignore);
            };
            Target::Task(Box::new(task.binding.clone()))
        } else if let Some(current) = self
            .current_target(runtime)
            .filter(|current| self.approval_focus.is_shown(current))
        {
            current
        } else {
            writeln!(
                self.diagnostics,
                "{}",
                ui_text(
                    "No displayed approval is available. Wait for the next approval prompt.",
                    "当前没有可处理的审批，请等下一条审批提示。"
                )
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        };
        let entry = match &target {
            Target::Task(task) => format!(
                "/tasks approve {}",
                single_line_terminal_text(&task.task_id)
            ),
            _ => "/approval".to_owned(),
        };
        match command {
            Command::Focus | Command::Task(_) => {
                self.write_approval_details(runtime, &target)?;
                let code = self.approval_focus.new_code()?;
                let parent = matches!(target, Target::Parent { .. });
                writeln!(
                    self.diagnostics,
                    "{} {code}",
                    ui_text("Approval code:", "审批验证码")
                )?;
                writeln!(
                    self.diagnostics,
                    "  /{code} allow   ({})",
                    ui_text("this call only", "仅此次调用")
                )?;
                if parent && runtime.can_allow_turn_edits() {
                    writeln!(
                        self.diagnostics,
                        "  /{code} allow edits   ({})",
                        ui_text("workspace edits for this request", "本次请求内的工作区修改")
                    )?;
                }
                if parent && runtime.can_allow_repeated_mcp_call() {
                    writeln!(
                        self.diagnostics,
                        "  /{code} allow repeat   ({})",
                        ui_text(
                            "identical calls until this Session closes",
                            "允许相同调用，直到本会话关闭"
                        )
                    )?;
                }
                writeln!(
                    self.diagnostics,
                    "  /{code} deny   {}   /{code} deny: <text>",
                    ui_text("or", "拒绝，或附说明")
                )?;
                write!(
                    self.diagnostics,
                    "{}",
                    ui_text(
                        "  /approval cancel   (leave pending) > ",
                        "  /approval cancel   （保留待审批状态）> "
                    )
                )?;
                self.diagnostics.flush()?;
                self.approval_focus.code = Some((code, target));
                if parent || self.parent_target().is_some() {
                    self.last_prompt = Some((self.view.runtime.revision, PromptKind::Approval));
                }
                return Ok(OwnerAction::Ignore);
            }
            Command::Cancel if chinese_ui() => writeln!(
                self.diagnostics,
                "仍在等待审批，草稿未变。输入 {entry} 继续核对。"
            )?,
            Command::Cancel => writeln!(
                self.diagnostics,
                "Approval still pending. Type {entry} to return. Your draft is unchanged."
            )?,
            Command::Usage => writeln!(self.diagnostics, "Usage: /approval [cancel]")?,
            Command::Decide(supplied, input)
                if active
                    .as_ref()
                    .is_some_and(|(code, bound)| code == supplied && bound == &target) =>
            {
                return self.decide_approval(runtime, target, input, &entry);
            }
            Command::Decide(..) if chinese_ui() => writeln!(
                self.diagnostics,
                "审批验证码错误或已失效。输入 {entry} 核对当前请求。"
            )?,
            Command::Decide(..) => writeln!(
                self.diagnostics,
                "Approval code expired or incorrect. Type {entry} to review the current request."
            )?,
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }

    fn decide_approval(
        &mut self,
        runtime: &SessionRuntime,
        target: Target,
        input: &str,
        entry: &str,
    ) -> io::Result<OwnerAction<()>> {
        if let Target::Parent {
            session, approval, ..
        } = &target
        {
            if input == "allow edits" && runtime.can_allow_turn_edits() {
                return Ok(OwnerAction::AllowTurnEdits {
                    command_id: command_id(runtime, "allow-turn-edits"),
                    cursor: runtime.cursor(),
                    metadata: (),
                });
            }
            if input == "allow repeat" && runtime.can_allow_repeated_mcp_call() {
                return Ok(OwnerAction::AllowRepeatedMcpCall {
                    command_id: command_id(runtime, "allow-repeated-mcp-call"),
                    session_id: session.clone(),
                    approval_id: approval.approval_id.clone(),
                    intent_digest: IntentDigest::new(approval.intent_digest.clone())
                        .expect("snapshot approval digest is non-empty"),
                    cursor: runtime.cursor(),
                    metadata: (),
                });
            }
        }
        let Some((decision, rejection_note)) = parse_approval_response(input) else {
            writeln!(
                self.diagnostics,
                "That choice is unavailable. Type {entry} to see the choices for this request."
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        };
        if let Err(reason) = validate_approval_rejection_note(decision, rejection_note.as_deref()) {
            writeln!(
                self.diagnostics,
                "Cannot deny with a note: {reason}. Type {entry} to retry."
            )?;
            self.diagnostics.flush()?;
            return Ok(OwnerAction::Ignore);
        }
        match target {
            Target::Parent {
                revision, approval, ..
            } => Ok(command_action(
                runtime,
                RuntimeCommand::Approval {
                    command_id: command_id(runtime, "approval"),
                    expected_revision: revision,
                    approval_id: approval.approval_id,
                    intent_digest: IntentDigest::new(approval.intent_digest)
                        .expect("snapshot approval digest is non-empty"),
                    decision,
                    rejection_note,
                },
            )),
            Target::Task(task) => {
                let response = CodingChildResponse {
                    binding: task.child,
                    decision,
                    rejection_note,
                };
                writeln!(
                    self.diagnostics,
                    "Waiting for task {} to save the response.",
                    single_line_terminal_text(&task.task_id)
                )?;
                self.diagnostics.flush()?;
                self.background_coding_submitted_responses
                    .insert(task.task_id, response.clone());
                Ok(OwnerAction::CodingChildResponse {
                    response: Box::new(response),
                })
            }
            Target::Child(binding) => {
                self.coding_child_response_pending = true;
                self.approval_focus.clear();
                writeln!(
                    self.diagnostics,
                    "Waiting for the coding child to accept the response."
                )?;
                self.diagnostics.flush()?;
                let response = CodingChildResponse {
                    binding: *binding,
                    decision,
                    rejection_note,
                };
                self.coding_child_submitted_response = Some(response.clone());
                Ok(OwnerAction::CodingChildResponse {
                    response: Box::new(response),
                })
            }
        }
    }

    pub(super) fn keep_approval_input(
        &mut self,
        runtime: &mut SessionRuntime,
        input: String,
    ) -> io::Result<OwnerAction<()>> {
        if input.is_empty() {
            return Ok(OwnerAction::Ignore);
        }
        let ordinary = self
            .shell_composer_input
            .as_ref()
            .unwrap_or(&self.rejected_input);
        if input.len() > MAX_CONTEXT_FRAGMENT_BYTES {
            writeln!(
                self.diagnostics,
                "Input exceeds the 64 KiB draft limit. Copy this line to keep it:\n{}",
                terminal_text(&input)
            )?;
        } else if self.one_turn
            || !self.input_draft_loaded
            || ordinary
                .as_ref()
                .is_some_and(|body| body.len() + 1 + input.len() > MAX_CONTEXT_FRAGMENT_BYTES)
        {
            // Keep the original composer intact when unavailable or full.
            use crate::session::EnqueueInputOutcome;
            match runtime.enqueue_interactive_follow_up(input.clone(), Vec::new(), false, None) {
                Ok(EnqueueInputOutcome::Queued(_, receipt)) => {
                    self.queue_paused = true;
                    self.apply_reservation_receipt(&receipt);
                    self.sync_durable_queue(runtime)?;
                    writeln!(
                        self.diagnostics,
                        "Input saved in the paused queue. Use /queue recall when idle to edit it."
                    )?;
                }
                Ok(EnqueueInputOutcome::Recovered(item, receipt)) => {
                    self.apply_reservation_receipt(&receipt);
                    writeln!(
                        self.diagnostics,
                        "Check /draft show {} for your input. {}",
                        terminal_text(&item.recovery_id),
                        terminal_text(item.reason.as_deref().unwrap_or_default())
                    )?;
                }
                Ok(EnqueueInputOutcome::NotReserved(_)) => {
                    writeln!(
                        self.diagnostics,
                        "Recovery capacity is full. Copy this unsaved line to keep it:\n{}",
                        terminal_text(&input)
                    )?;
                }
                Err(error) => {
                    writeln!(
                        self.diagnostics,
                        "Could not confirm the save: {}. Copy this line to keep it:\n{}",
                        terminal_text(&error.to_string()),
                        terminal_text(&input)
                    )?;
                    self.report_unconfirmed_reservation(runtime)?;
                }
            }
        } else {
            if let Some(ordinary) = self.shell_composer_input.take() {
                self.rejected_input = ordinary;
            }
            if let Some(body) = &mut self.rejected_input {
                body.push('\n');
                body.push_str(&input);
            } else {
                self.rejected_input = Some(input);
            }
            self.advance_composer_version();
            self.observe_composer_change();
            writeln!(
                self.diagnostics,
                "Unsent draft: {}\nUse /approval to decide or /retry when idle to send the draft.",
                terminal_text(&input_preview(
                    self.rejected_input.as_deref().unwrap_or_default()
                ))
            )?;
        }
        self.diagnostics.flush()?;
        Ok(OwnerAction::Ignore)
    }
}

pub(super) fn write_child_details(
    output: &mut dyn Write,
    prompt: &CodingChildPrompt,
) -> io::Result<()> {
    writeln!(output, "  operation: {}", terminal_text(&prompt.operation))?;
    write_permission_values(output, "resource", &prompt.resources)?;
    if matches!(
        prompt.operation.as_str(),
        PROCESS_RUN_OPERATION | VERIFICATION_RUN_OPERATION
    ) {
        writeln!(
            output,
            "  {}",
            crate::view::process_scope_label(&prompt.resources)
        )?;
    } else {
        write_permission_values(output, "egress", &prompt.egress)?;
    }
    writeln!(output, "  risk: {}", terminal_text(&prompt.risk))?;
    if let Some(preview) = &prompt.managed_edit_preview {
        writeln!(output, "  managed edit preview:")?;
        writeln!(output, "{}", terminal_text(preview))?;
    }
    if let Some(arguments) = &prompt.command_arguments {
        writeln!(output, "  command arguments:")?;
        writeln!(output, "{}", terminal_text(arguments))?;
    }
    Ok(())
}
