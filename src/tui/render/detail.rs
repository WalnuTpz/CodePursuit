use super::RenderSnapshot;
use super::transcript::{operation_text, pretty_json, tool_arguments, tool_state_label};
use crate::coding_child::CodingChildPrompt;
use crate::interface::{InterfaceCauseClass, RECOVERY_REMEDIATION, SnapshotTurnState};
use crate::owner::ProcessLiveOutput;
use crate::terminal_text::terminal_text;
use crate::tool_output::operation_label;
use crate::view::{BackgroundTaskView, tool_risk_summary};
use crate::{
    EffectRecoveryView, PermissionReviewStatusView, ProductViewContent, ProductViewItem,
    ProviderUsageView, TaskPlanStepStatusView, ToolPrincipalKindView, ToolView, UsageFinalityView,
    UsageSourceView,
};
use codepursuit_protocol::{
    CanonicalToolOutcome, EffectDisposition, EffectOutcome, ToolNotExecutedReason, ToolResult,
    ToolResultContent, ToolResultInjectionBoundary, ToolResultSensitivity,
};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use std::borrow::Cow;
use unicode_width::UnicodeWidthStr;

use crate::tui::InspectorTarget;
use crate::tui::input_recovery::RecoveryPanel;
use crate::tui::inspection::ManagedDetail;
use crate::tui::{chinese_ui, style, ui_text};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ActionKind {
    Approval,
    PermissionReview,
    Question,
    Recovery,
    Problem,
}

pub(super) struct ActionCard {
    pub(super) kind: ActionKind,
    title: String,
    process_scope: Option<&'static str>,
    lines: Vec<Line<'static>>,
    prompt: String,
}

pub(super) fn project_action(snapshot: &RenderSnapshot) -> Option<ActionCard> {
    if !snapshot.approval_waiting
        && let Some(prompt) = snapshot.coding_child_prompt.as_ref()
    {
        return Some(coding_child_action(
            prompt,
            snapshot.coding_child_response_pending,
        ));
    }
    let turn = snapshot.view.runtime.turn.as_ref();
    if !turn.is_some_and(|turn| turn.state == SnapshotTurnState::RecoveryRequired)
        && let Some(problem) = snapshot
            .problem
            .as_ref()
            .filter(|problem| problem.code == "input_draft.save_failed")
    {
        let unknown = problem
            .message
            .starts_with("The unsent input draft save outcome is unknown:");
        return Some(ActionCard {
            kind: ActionKind::Problem,
            process_scope: None,
            title: if unknown {
                ui_text("Draft save unknown", "草稿保存结果未知")
            } else {
                ui_text("Draft not saved", "草稿未保存")
            }
            .to_owned(),
            lines: vec![Line::from(if unknown {
                ui_text("Draft save outcome is unknown", "尚未确认草稿是否保存")
            } else {
                ui_text("Unsent input was not saved", "未发送的输入尚未保存")
            })],
            prompt: ui_text("Ctrl+Q retry · F3 details", "Ctrl+Q 重试 · F3 详情").to_owned(),
        });
    }
    let recovery = turn.is_some_and(|turn| turn.state == SnapshotTurnState::RecoveryRequired)
        || snapshot
            .problem
            .as_ref()
            .is_some_and(|problem| problem.cause_class == InterfaceCauseClass::Recovery);
    if recovery {
        let mut lines = Vec::new();
        if let Some(guidance) = snapshot.view.unresolved_tool_guidance() {
            lines.push(Line::from(terminal_text(&guidance).into_owned()));
        }
        if let Some(problem) = &snapshot.problem {
            lines.push(detail_pair(
                terminal_text(&problem.code).into_owned(),
                terminal_text(&problem.message).into_owned(),
            ));
            lines.push(Line::from(terminal_text(&problem.remediation).into_owned()));
        } else {
            lines.push(Line::from(ui_text(
                "The durable Turn requires recovery review before further mutation.",
                "本轮仍有待核对的操作，请先检查实际结果再继续修改。",
            )));
            lines.push(Line::from(ui_text(RECOVERY_REMEDIATION,
                "运行 codepursuit inspect --config <config.json> <session> 或 codepursuit export --config <config.json> <session>。如果有更早的检查点，先用 codepursuit rewind --config <config.json> <session> 预览。核对范围后，带上 --apply --confirm-scope <preview-id> 创建或继续子会话。受管回退无法撤销进程的非受管写入、外部影响或结果未知的操作（OutcomeUnknown）。保留当前会话可避免再次修改。"
            )));
        }
        return Some(ActionCard {
            kind: ActionKind::Recovery,
            process_scope: None,
            title: ui_text("Recovery required", "需要恢复").to_owned(),
            lines,
            prompt: ui_text(
                "Ctrl+O inspect · Ctrl+Q leave the Session unchanged",
                "Ctrl+O 详情 · Ctrl+Q 保持会话原样并退出",
            )
            .to_owned(),
        });
    }
    if let Some(review) = snapshot.view.permission_review.as_ref()
        && review.status == PermissionReviewStatusView::Pending
    {
        let mut lines = vec![detail_pair(
            ui_text("Operation", "操作"),
            review.operation.clone(),
        )];
        lines.push(Line::from(
            ui_text("The bounded automatic reviewer is checking host scope; no user approval is being requested yet.", "正在自动审核主机访问范围，暂时无需你审批。"),
        ));
        if !review.usage.is_empty() {
            lines.push(detail_pair(
                ui_text("Reviewer usage", "审核用量"),
                permission_review_usage(review),
            ));
        }
        return Some(ActionCard {
            kind: ActionKind::PermissionReview,
            process_scope: None,
            title: ui_text("Automatic review in progress", "自动审核中").to_owned(),
            lines,
            prompt: ui_text(
                "Esc interrupt · Ctrl+O inspect · Y/Enter has no effect while review runs",
                "Esc 中断 · Ctrl+O 详情 · 审核期间 Y/Enter 无效",
            )
            .to_owned(),
        });
    }
    if snapshot.approval_waiting {
        return None;
    }
    if let Some(approval) = turn.and_then(|turn| turn.pending_approvals.first()) {
        let tool = crate::tui::approval_tool(&snapshot.view, approval).map(|(_, tool)| tool);
        let mut lines = Vec::new();
        if let Some(tool) = tool {
            let action = crate::tool_output::approval_action_summary(tool);
            lines.push(
                Line::from(format!(
                    "{} · {}",
                    operation_text(operation_label(tool)),
                    terminal_text(&action)
                ))
                .style(style::emphasis()),
            );
            if crate::tool_output::is_process(tool) {
                lines.push(Line::from(crate::view::process_scope_label(
                    &tool.resources,
                )));
                if let Some(scope) = snapshot.view.requested_process_scope(&approval.approval_id) {
                    lines.push(Line::from(scope.to_owned()));
                }
                if let Some(cwd) = tool
                    .resources
                    .iter()
                    .find_map(|s| s.strip_prefix("process_cwd:"))
                {
                    lines.push(Line::from(format!(
                        "{} {}",
                        ui_text("Run in", "运行目录"),
                        terminal_text(cwd)
                    )));
                }
            }
            lines.push(detail_pair(ui_text("Scope", "范围"), display_risk(tool)));
        }
        if let Some(review) = snapshot.view.permission_review.as_ref()
            && review.status != PermissionReviewStatusView::Pending
        {
            lines.push(detail_pair(
                ui_text("Automatic review", "自动审核"),
                permission_review_status(review),
            ));
            if let Some(reason) = &review.reason {
                lines.push(detail_pair(
                    ui_text("Review note", "审核说明"),
                    terminal_text(reason).into_owned(),
                ));
            }
            if !review.usage.is_empty() {
                lines.push(detail_pair(
                    ui_text("Reviewer usage", "审核用量"),
                    permission_review_usage(review),
                ));
            }
        }
        if snapshot.interactive_approval && snapshot.can_allow_turn_edits {
            lines.push(Line::from(ui_text("A allows workspace file creation, editing, deletion, and moves for this request. Commands still need approval; reopening asks again.", "A 仅限本次请求。 允许在工作区创建、修改、删除和移动文件。 命令仍需审批，重开会话后需重新授权。")));
        }
        if let Some(tool) = tool {
            if tool.operation == crate::research::RESEARCH_OPERATION {
                let scope = crate::view::research_approval_scope(tool);
                for source in &scope.mcp_search_sources {
                    lines.push(detail_pair(
                        ui_text("MCP search", "MCP 搜索"),
                        terminal_text(&source.disclosure()).into_owned(),
                    ));
                }
            }
            if snapshot.can_allow_repeated_mcp_call {
                lines.push(detail_pair(
                    ui_text("Principal", "执行主体"),
                    format!(
                        "{}/{}",
                        principal_kind_label(tool.principal_kind),
                        terminal_text(&tool.principal_id)
                    ),
                ));
                lines.push(detail_pair(
                    ui_text("Workspace ID", "工作区 ID"),
                    snapshot
                        .disclosure
                        .workspace
                        .workspace_id
                        .as_str()
                        .to_owned(),
                ));
                for (label, values) in [
                    (ui_text("Resource", "资源"), tool.resources.as_slice()),
                    (
                        ui_text("Egress", "外发目标"),
                        tool.egress_destinations.as_slice(),
                    ),
                ] {
                    if values.is_empty() {
                        lines.push(detail_pair(label, ui_text("none", "无")));
                    } else {
                        lines.extend(
                            values
                                .iter()
                                .filter(|value| {
                                    !value.starts_with("mcp-header-map-sha256:")
                                        && !value.starts_with("coding-merged:v1:")
                                })
                                .map(|value| detail_pair(label, terminal_text(value).into_owned())),
                        );
                    }
                }
                for effect in &tool.effects {
                    lines.push(detail_pair(
                        ui_text("Effect recovery", "操作恢复方式"),
                        recovery_label(effect.recovery),
                    ));
                }
                lines.push(Line::from(ui_text(
                    "Identical repeats are separate calls and may have side effects.",
                    "P 允许重复相同调用， 仅在本次打开期间有效。 每次调用独立执行，都可能产生副作用。",
                )));
            } else if !tool.egress_destinations.is_empty() {
                lines.push(detail_pair(
                    ui_text("Egress", "外发目标"),
                    joined_or_none(&tool.egress_destinations),
                ));
            }
            if let Some(edit) = snapshot
                .edit_preview
                .as_ref()
                .filter(|edit| edit.tool_call_id == tool.tool_call_id)
            {
                if let Some(destination) = edit.move_destination.as_ref() {
                    lines.push(detail_pair(ui_text("Source", "来源"), edit.path.clone()));
                    lines.push(detail_pair(
                        ui_text("Destination", "目标"),
                        destination.clone(),
                    ));
                    lines.push(detail_heading(ui_text(
                        "Atomic no-overwrite file move",
                        "原子移动文件，不覆盖已有目标",
                    )));
                    lines.push(Line::from(ui_text(
                        "The source inode and ordinary permissions are preserved.",
                        "保留源文件的 inode 和普通权限。",
                    )));
                } else {
                    lines.push(detail_pair(ui_text("File", "文件"), edit.path.clone()));
                }
                if let Some(diff) = &edit.integration_diff {
                    lines.extend(diff.iter().map(|line| diff_line(&terminal_text(line))));
                } else if edit.move_destination.is_none() {
                    if edit.delete {
                        lines.push(detail_heading(ui_text("Delete this file", "删除该文件")));
                        lines.push(Line::from(ui_text(
                            "Original bytes are retained for managed rewind.",
                            "保留原始内容，供受管回退使用。",
                        )));
                    } else if !edit.edits.is_empty() {
                        for (index, replacement) in edit.edits.iter().enumerate() {
                            lines.push(detail_heading(&format!(
                                "{} {}{}",
                                ui_text("Edit", "编辑"),
                                index + 1,
                                ui_text(": replace this exact text", " · 精确替换以下文本")
                            )));
                            let old_text = terminal_text(&replacement.old_text);
                            append_code(&mut lines, old_text.as_ref(), style::removed());
                            lines.push(detail_heading(ui_text("With", "替换为")));
                            let new_text = terminal_text(&replacement.new_text);
                            append_code(&mut lines, new_text.as_ref(), style::added());
                        }
                    } else {
                        lines.push(detail_heading(ui_text(
                            "Write these contents",
                            "写入以下内容",
                        )));
                        append_code(&mut lines, &edit.new_text, style::added());
                    }
                }
                if !edit.delete
                    && edit.move_destination.is_none()
                    && edit.integration_diff.is_none()
                {
                    lines.push(Line::from(ui_text("Missing parent directories are created. File contents are covered by managed rewind.", "自动创建缺少的父目录。文件内容支持受管回退。")));
                }
            } else {
                let arguments = if snapshot.can_allow_repeated_mcp_call {
                    pretty_json(&tool.arguments)
                } else {
                    detail_arguments(tool)
                };
                append_code(&mut lines, &arguments, style::emphasis());
            }
        }
        lines.push(detail_pair(
            ui_text("Approval", "审批"),
            terminal_text(approval.approval_id.as_str()).into_owned(),
        ));
        return Some(ActionCard {
            kind: ActionKind::Approval,
            title: if snapshot.interactive_approval {
                ui_text("Approval required", "需要审批")
            } else if snapshot.disclosure.approval_policy == "external" {
                ui_text("External approval", "外部审批")
            } else {
                ui_text("Review only", "仅供查看")
            }
            .to_owned(),
            process_scope: tool
                .filter(|tool| crate::tool_output::is_process(tool))
                .map(|tool| process_scope_banner(&tool.resources)),
            lines,
            prompt: if snapshot.interactive_approval && snapshot.can_allow_repeated_mcp_call {
                ui_text("Y/Enter once · P repeat until Session close · N deny · R note · Esc back · Ctrl+O inspect", "Y/Enter 仅允许一次 · P 关闭会话前可重复 · N 拒绝 · R 附言拒绝 · Esc 返回 · Ctrl+O 详情")
                    .to_owned()
            } else if snapshot.interactive_approval && snapshot.can_allow_turn_edits {
                ui_text("Y/Enter once · A edits this request · N deny · R deny with note · Esc back · Ctrl+O inspect", "Y/Enter 仅允许一次 · A 本轮编辑 · N 拒绝 · R 拒绝并说明理由 · Esc 返回 · Ctrl+O 详情")
                    .to_owned()
            } else if snapshot.interactive_approval {
                ui_text("Y/Enter allow this exact intent once · N deny · R deny with note · Esc back · Ctrl+O inspect", "Y/Enter 仅允许此操作一次 · N 拒绝 · R 拒绝并说明理由 · Esc 返回 · Ctrl+O 详情")
                    .to_owned()
            } else if snapshot.disclosure.approval_policy == "external" {
                ui_text(
                    "Leave with Ctrl+Q, then use the external Headless controller.",
                    "按 Ctrl+Q 退出，再用外部 Headless 控制端审批。",
                )
                .to_owned()
            } else {
                ui_text(
                    "The current policy has no approval channel.",
                    "当前策略未提供审批渠道。",
                )
                .to_owned()
            },
        });
    }
    if let Some(interaction) = turn.and_then(|turn| turn.pending_interaction.as_ref()) {
        let mut lines = interaction
            .question
            .lines()
            .map(|line| Line::from(terminal_text(line).into_owned()))
            .collect::<Vec<_>>();
        if let Some(choices) = &interaction.choices {
            for (index, choice) in choices.iter().enumerate() {
                let label = format!("  {}. ", index + 1);
                for (row, line) in choice.lines().enumerate() {
                    let prefix = if row == 0 {
                        label.clone()
                    } else {
                        " ".repeat(label.len())
                    };
                    lines.push(Line::from(vec![
                        Span::styled(prefix, style::focus()),
                        Span::raw(terminal_text(line).into_owned()),
                    ]));
                }
            }
        }
        return Some(ActionCard {
            kind: ActionKind::Question,
            process_scope: None,
            title: ui_text("Your input is needed", "请回答").to_owned(),
            lines,
            prompt: ui_text(
                "Enter submits · /answer TEXT sends literal text · Esc interrupts Turn",
                "Enter 提交 · /answer TEXT 原样发送文本 · Esc 中断本轮",
            )
            .to_owned(),
        });
    }
    snapshot
        .problem
        .as_ref()
        .map(|problem| {
            let mut lines = vec![
                Line::from(terminal_text(&problem.message).into_owned()),
                Line::from(terminal_text(&problem.remediation).into_owned()),
            ];
            if problem.code == "session.provider_not_started"
                && let Some((summary, _)) = snapshot.view.current_dispatch_not_started_details()
            {
                lines.push(detail_pair(
                    ui_text("Current attempt", "本次尝试"),
                    terminal_text(&summary).into_owned(),
                ));
            }
            ActionCard {
                kind: ActionKind::Problem,
                process_scope: None,
                title: terminal_text(&problem.code).into_owned(),
                lines,
                prompt: ui_text("Esc dismiss", "Esc 关闭").to_owned(),
            }
        })
        .or_else(|| {
            turn.filter(|turn| turn.state == SnapshotTurnState::Failed)?;
            let (summary, guidance) = snapshot.view.current_dispatch_not_started_details()?;
            Some(ActionCard {
                kind: ActionKind::Problem,
                process_scope: None,
                title: ui_text("Not sent · Ctrl+O inspect", "未发送 · Ctrl+O 详情").to_owned(),
                lines: vec![
                    detail_pair(
                        ui_text("Request", "请求"),
                        terminal_text(&summary).into_owned(),
                    ),
                    detail_pair(ui_text("Guidance", "建议"), guidance),
                ],
                prompt: ui_text(
                    "Edit message and press Enter · ↑ recall · Ctrl+O inspect",
                    "修改后按 Enter 发送 · ↑ 调回消息 · Ctrl+O 详情",
                )
                .to_owned(),
            })
        })
        .or_else(|| {
            turn.filter(|turn| {
                matches!(
                    turn.state,
                    SnapshotTurnState::Failed | SnapshotTurnState::Interrupted
                )
            })?;
            let attempt = snapshot.view.current_attempt.as_ref()?;
            let rejection = attempt.response_rejection?;
            let mut lines = Vec::new();
            if attempt.outcome == Some(crate::ModelAttemptOutcomeView::Completed) {
                lines.push(detail_pair(
                    ui_text("Request", "请求"),
                    ui_text("Provider completed", "模型服务已完成请求"),
                ));
            }
            lines.push(detail_pair(
                ui_text("Local rejection", "本地拒绝原因"),
                crate::view::response_rejection_summary(rejection),
            ));
            lines.push(detail_pair(
                ui_text("Guidance", "建议"),
                crate::view::response_rejection_guidance(rejection),
            ));
            Some(ActionCard {
                kind: ActionKind::Problem,
                process_scope: None,
                title: ui_text(
                    "Response not accepted · Ctrl+O inspect",
                    "回复未被接收 · Ctrl+O 详情",
                )
                .to_owned(),
                lines,
                prompt: ui_text(
                    "Edit message and press Enter · ↑ recall · Ctrl+O inspect",
                    "修改后按 Enter 发送 · ↑ 调回消息 · Ctrl+O 详情",
                )
                .to_owned(),
            })
        })
        .or_else(|| {
            let cause = turn
                .filter(|turn| turn.state == SnapshotTurnState::Failed)
                .and_then(|_| snapshot.view.current_attempt.as_ref())
                .and_then(|attempt| attempt.terminal_cause.as_ref())?;
            Some(ActionCard {
                kind: ActionKind::Problem,
                process_scope: None,
                title: ui_text("Request failed · Ctrl+O inspect", "请求失败 · Ctrl+O 详情")
                    .to_owned(),
                lines: vec![
                    detail_pair(
                        ui_text("Reason", "原因"),
                        terminal_text(&cause.summary()).into_owned(),
                    ),
                    detail_pair(
                        ui_text("Guidance", "建议"),
                        terminal_text(&snapshot.view.provider_guidance(cause)).into_owned(),
                    ),
                ],
                prompt: ui_text(
                    "Edit message and press Enter · ↑ recall · Ctrl+O inspect",
                    "修改后按 Enter 发送 · ↑ 调回消息 · Ctrl+O 详情",
                )
                .to_owned(),
            })
        })
}

// Pretty JSON escapes C0 controls, but the terminal can still drop DEL and C1
// or reorder text around directional controls. Keep the preview valid JSON.
fn detail_arguments(tool: &ToolView) -> String {
    use std::fmt::Write as _;

    let json = tool_arguments(tool);
    if !crate::tool_output::is_terminal_input(tool) {
        return json;
    }
    let mut visible = String::with_capacity(json.len());
    for ch in json.chars() {
        if ch >= '\u{7f}' && ch.escape_debug().len() > 1 {
            for unit in ch.encode_utf16(&mut [0; 2]) {
                write!(visible, "\\u{unit:04x}").expect("writing to a String cannot fail");
            }
        } else {
            visible.push(ch);
        }
    }
    visible
}

fn display_risk(tool: &ToolView) -> String {
    if !chinese_ui() {
        return tool_risk_summary(tool);
    }
    if crate::tool_output::is_process(tool)
        && crate::view::process_scope(&tool.resources).0 == "host"
    {
        let mut risk = "命令可联网并访问主机文件，包括可读的凭据。 文件修改不受管。".to_owned();
        if tool.state == crate::ToolViewState::ApprovalPending {
            risk.push_str(" 如需离线执行，请拒绝并另行要求使用 Strong 工作区命令。");
        }
        return risk;
    }
    if tool.principal_kind == ToolPrincipalKindView::Mcp {
        return if tool.egress_destinations.is_empty() {
            "本地 MCP 调用，在声明范围内可能产生副作用。"
        } else {
            "远程 MCP 调用，可能改变外部服务状态。"
        }
        .to_owned();
    }
    if tool.egress_destinations.is_empty() {
        if crate::tool_output::is_process(tool) {
            return "执行命令，工作区文件修改不受管。".to_owned();
        }
        if tool.operation == codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1 {
            return match operation_label(tool) {
                "Delete" => "受管删除工作区文件",
                "Move" => "受管移动工作区文件",
                _ => "受管修改工作区文件",
            }
            .to_owned();
        }
    }
    tool_risk_summary(tool)
}

fn process_scope_banner(resources: &[String]) -> &'static str {
    if crate::view::process_scope(resources).0 == "host" {
        ui_text("Host files + network", "主机文件和网络")
    } else {
        ui_text("Workspace files · offline", "工作区文件 · 禁止联网")
    }
}

fn coding_child_action(prompt: &CodingChildPrompt, response_pending: bool) -> ActionCard {
    let source = prompt.binding.child_session_id.as_str();
    let mut lines = vec![detail_pair(
        ui_text("Source", "来源"),
        format!("{} {source}", ui_text("coding child Session", "编程子会话")),
    )];
    lines.push(detail_pair(
        ui_text("Operation", "操作"),
        terminal_text(&prompt.operation).into_owned(),
    ));
    if prompt.resources.is_empty() {
        lines.push(detail_pair(
            ui_text("Resource", "资源"),
            ui_text("none", "无"),
        ));
    }
    for resource in &prompt.resources {
        lines.push(detail_pair(
            ui_text("Resource", "资源"),
            terminal_text(resource).into_owned(),
        ));
    }
    let process = matches!(
        prompt.operation.as_str(),
        crate::PROCESS_RUN_OPERATION | crate::VERIFICATION_RUN_OPERATION
    );
    if process {
        lines.push(Line::from(crate::view::process_scope_label(
            &prompt.resources,
        )));
    } else if prompt.egress.is_empty() {
        lines.push(detail_pair(
            ui_text("Egress", "外发目标"),
            ui_text("none", "无"),
        ));
    }
    for destination in &prompt.egress {
        lines.push(detail_pair(
            ui_text("Egress", "外发目标"),
            terminal_text(destination).into_owned(),
        ));
    }
    lines.push(detail_pair(
        ui_text("Risk", "风险"),
        terminal_text(&prompt.risk).into_owned(),
    ));
    if let Some(arguments) = &prompt.command_arguments {
        lines.push(detail_heading(ui_text("Command arguments", "命令参数")));
        lines.extend(
            arguments
                .lines()
                .map(|line| Line::from(terminal_text(line).into_owned())),
        );
    }
    if let Some(preview) = &prompt.managed_edit_preview {
        lines.push(detail_heading(ui_text(
            "Managed edit preview",
            "受管编辑预览",
        )));
        lines.extend(
            preview
                .lines()
                .map(|line| Line::from(terminal_text(line).into_owned())),
        );
    }
    ActionCard {
        kind: ActionKind::Approval,
        title: ui_text("Coding child needs approval", "编程子任务需要审批").to_owned(),
        process_scope: process.then(|| process_scope_banner(&prompt.resources)),
        lines,
        prompt: if prompt.risk.starts_with("Background task ") && response_pending {
            ui_text(
                "Waiting for coding child response · S stop task · PgUp/PgDn preview",
                "等待编程子任务回复 · S 停止任务 · PgUp/PgDn 预览",
            )
            .to_owned()
        } else if prompt.risk.starts_with("Background task ") {
            ui_text(
                "Y/Enter allow · N deny · R deny with note · S stop task · PgUp/PgDn preview",
                "Y/Enter 允许 · N 拒绝 · R 拒绝并说明理由 · S 停止任务 · PgUp/PgDn 预览",
            )
            .to_owned()
        } else if response_pending {
            ui_text(
                "Waiting for coding child response · Esc interrupt · PgUp/PgDn preview",
                "等待编程子任务回复 · Esc 中断 · PgUp/PgDn 预览",
            )
            .to_owned()
        } else {
            ui_text("Y/Enter allow this exact intent once · N deny · R deny with note · Esc back · PgUp/PgDn preview", "Y/Enter 仅允许此操作一次 · N 拒绝 · R 拒绝并说明理由 · Esc 返回 · PgUp/PgDn 预览")
                .to_owned()
        },
    }
}

pub(super) fn action_height(action: &ActionCard, area: Rect) -> u16 {
    let width = area.width.saturating_sub(4).max(1) as usize;
    let rows = action
        .lines
        .iter()
        .map(|line| line.width().max(1).div_ceil(width))
        .sum::<usize>()
        .saturating_add(3) as u16;
    let reserve = if action.kind == ActionKind::Approval && area.height < 18 {
        3
    } else {
        10
    };
    rows.clamp(4, area.height.saturating_sub(reserve).max(4))
}

fn action_style(action: &ActionCard) -> Style {
    match action.kind {
        ActionKind::Approval => style::warning(),
        ActionKind::PermissionReview | ActionKind::Question => style::focus(),
        ActionKind::Recovery | ActionKind::Problem => style::error(),
    }
}

fn action_paragraph(action: &ActionCard) -> Paragraph<'static> {
    Paragraph::new(Text::from(action.lines.clone())).wrap(Wrap { trim: false })
}

pub(super) fn action_scroll_limit(action: &ActionCard, area: Rect) -> u16 {
    action_paragraph(action)
        .line_count(area.width.saturating_sub(2))
        .saturating_sub(usize::from(area.height.saturating_sub(3)))
        .min(usize::from(u16::MAX)) as u16
}

pub(super) fn approval_fits(area: Rect) -> bool {
    area.height >= 4 && area.width >= 32
}

pub(super) fn render_action(
    frame: &mut Frame<'_>,
    area: Rect,
    action: &ActionCard,
    scroll: u16,
    snapshot: &RenderSnapshot,
) {
    let action_style = action_style(action);
    let local = snapshot.interactive_approval || snapshot.coding_child_prompt.is_some();
    if action.kind == ActionKind::Approval && !approval_fits(area) {
        let hint = if local {
            ui_text(
                "Esc back · Enlarge to decide",
                "Esc 返回 · 放大终端后再审批",
            )
        } else {
            ui_text("Ctrl+Q leave pending", "Ctrl+Q 保留待审批项")
        };
        frame.render_widget(Paragraph::new(hint).style(action_style), area);
        return;
    }
    let mut block = Block::default()
        .title(format!(" {} ", action.title))
        .borders(Borders::ALL)
        .border_style(action_style);
    if let Some(scope) = action.process_scope {
        block = block.title_bottom(format!(" {scope} "));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let scroll = scroll.min(action_scroll_limit(action, area));
    let body = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(1),
    );
    frame.render_widget(action_paragraph(action).scroll((scroll, 0)), body);
    if action.kind == ActionKind::Approval
        && matches!(snapshot.decision, crate::tui::DecisionFrame::Approval(_))
        && !body.is_empty()
    {
        frame.set_cursor_position((body.x, body.y));
    }
    if inner.height > 0 {
        let prompt = Rect::new(inner.x, inner.bottom() - 1, inner.width, 1);
        frame.render_widget(
            Paragraph::new(match snapshot.recovery_panel.as_ref() {
                Some(RecoveryPanel::List { .. }) => ui_text(
                    "Action waiting · Esc back to return",
                    "操作待处理 · Esc 返回",
                ),
                Some(RecoveryPanel::Edit(_)) => ui_text(
                    "Action waiting · save/cancel to return",
                    "操作待处理 · 保存或取消后返回",
                ),
                None if action.kind == ActionKind::Approval && inner.width < 90 => {
                    if local {
                        ui_text("PgUp/PgDn details · Esc back", "PgUp/PgDn 详情 · Esc 返回")
                    } else {
                        ui_text(
                            "PgUp/PgDn details · Ctrl+O inspect",
                            "PgUp/PgDn 滚动 · Ctrl+O 详情",
                        )
                    }
                }
                None if action.kind == ActionKind::Question
                    && usize::from(inner.width) < action.prompt.width() =>
                {
                    if inner.width >= 43 {
                        ui_text(
                            "Enter answer · Esc interrupt · /answer TEXT",
                            "Enter 回答 · Esc 中断 · /answer TEXT",
                        )
                    } else if inner.width >= 28 {
                        ui_text("Enter answer · Esc interrupt", "Enter 回答 · Esc 中断")
                    } else {
                        ui_text("Enter send · Esc stop", "Enter 发送 · Esc 停止")
                    }
                }
                None => action.prompt.as_str(),
            })
            .style(action_style.add_modifier(Modifier::BOLD)),
            prompt,
        );
    }
}

fn permission_review_status(review: &crate::PermissionReviewView) -> String {
    match review.status {
        PermissionReviewStatusView::Pending => ui_text("pending", "待处理").to_owned(),
        PermissionReviewStatusView::Allowed => ui_text("allowed", "已允许").to_owned(),
        PermissionReviewStatusView::Denied => ui_text(
            "denied; manual approval remains available",
            "自动审核拒绝，仍可手动审批",
        )
        .to_owned(),
        PermissionReviewStatusView::Uncertain => ui_text(
            "uncertain; manual approval remains available",
            "自动审核未能确定，仍可手动审批",
        )
        .to_owned(),
        PermissionReviewStatusView::Cancelled => ui_text("cancelled", "已取消").to_owned(),
    }
}

fn permission_review_usage(review: &crate::PermissionReviewView) -> String {
    let Some(usage) = review.usage.last() else {
        return "not reported".to_owned();
    };
    let mut parts = Vec::new();
    if let Some(input) = usage.input_tokens {
        parts.push(format!("input {input}"));
    }
    if let Some(output) = usage.output_tokens {
        parts.push(format!("output {output}"));
    }
    if let Some(total) = usage.total_tokens {
        parts.push(format!("total {total}"));
    }
    let source = match usage.source {
        UsageSourceView::ProviderReported => "provider-reported",
        UsageSourceView::LocalEstimate => "local estimate",
    };
    if parts.is_empty() {
        format!("{source}; reported without token counts")
    } else {
        format!("{source}; {}", parts.join(", "))
    }
}

pub(super) fn render_inspector(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &RenderSnapshot,
    target: InspectorTarget,
) {
    let (title, lines) = inspector_content(snapshot, target);
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .block(
                Block::default()
                    .title(format!(" {title} "))
                    .borders(Borders::ALL)
                    .border_style(style::focus()),
            )
            .wrap(Wrap { trim: false })
            .scroll((snapshot.inspector_scroll, 0)),
        area,
    );
    if area.width > 2 && area.height > 2 {
        frame.set_cursor_position((area.x + 1, area.y + 1));
    }
}

pub(super) fn inspector_content(
    snapshot: &RenderSnapshot,
    target: InspectorTarget,
) -> (String, Vec<Line<'static>>) {
    match target {
        InspectorTarget::Session => (
            format!(
                "{} · 1/{}",
                ui_text("Session", "会话"),
                tool_item_indexes(&snapshot.view.items).len() + 1
            ),
            session_inspector_lines(snapshot),
        ),
        InspectorTarget::Tool(item_index) => {
            let tools = tool_item_indexes(&snapshot.view.items);
            let position = tools
                .iter()
                .position(|candidate| *candidate == item_index)
                .map_or(1, |position| position + 2);
            if let ProductViewContent::ToolRejected {
                operation,
                arguments,
                message,
                ..
            } = &snapshot.view.items[item_index].content
            {
                let mut lines = vec![
                    detail_pair(ui_text("Operation", "操作"), operation.clone()),
                    detail_pair(
                        ui_text("Status", "状态"),
                        ui_text("not executed — proposal rejected", "提议已拒绝，未执行"),
                    ),
                    detail_pair(ui_text("Error", "错误"), message.clone()),
                    detail_heading(ui_text("Proposed arguments", "提议的参数")),
                ];
                append_code(&mut lines, arguments, style::emphasis());
                return (
                    format!(
                        "{} {position}/{} · {}",
                        ui_text("Activity", "活动"),
                        tools.len() + 1,
                        ui_text("Rejected", "已拒绝")
                    ),
                    lines,
                );
            }
            let ProductViewContent::Tool(tool) = &snapshot.view.items[item_index].content else {
                unreachable!("the inspector Tool index points to a Tool")
            };
            (
                format!(
                    "{} {position}/{} · {}",
                    ui_text("Activity", "活动"),
                    tools.len() + 1,
                    operation_text(operation_label(tool))
                ),
                tool_inspector_lines_with_output(
                    tool,
                    super::process_output_for_tool(snapshot, tool),
                    &snapshot.managed_details,
                    snapshot.tool_output_page.as_ref(),
                ),
            )
        }
        InspectorTarget::BackgroundTask(task_index) => {
            let tasks = &snapshot.view.background_tasks;
            let task = tasks
                .get(task_index)
                .expect("background task inspector index is current");
            (
                format!(
                    "{} {}/{}",
                    ui_text("Background task", "后台任务"),
                    task_index + 1,
                    tasks.len()
                ),
                background_task_inspector_lines(
                    task,
                    snapshot
                        .background_task_output_page
                        .as_ref()
                        .filter(|page| page.task_id == task.task_id),
                ),
            )
        }
    }
}

pub(super) fn inspector_scroll_limit(lines: &[Line<'static>], area: Rect) -> u16 {
    let content_height = area.height.saturating_sub(2);
    Paragraph::new(Text::from(lines.to_vec()))
        .wrap(Wrap { trim: false })
        .line_count(area.width.saturating_sub(2))
        .saturating_sub(usize::from(content_height))
        .min(usize::from(u16::MAX)) as u16
}

fn background_task_inspector_lines(
    task: &BackgroundTaskView,
    output_page: Option<&super::super::BackgroundTaskOutputPageView>,
) -> Vec<Line<'static>> {
    if task.kind == "coding" {
        let mut lines = vec![
            detail_heading(ui_text("Background coding", "后台编程")),
            detail_pair(ui_text("Task ID", "任务 ID"), task.task_id.clone()),
            detail_pair(ui_text("State", "状态"), task.state.clone()),
            detail_pair(
                ui_text("Child Session", "子会话"),
                terminal_text(task.child_session_id.as_deref().unwrap_or("unknown")).into_owned(),
            ),
            detail_pair(
                ui_text("Task", "任务"),
                terminal_text(task.objective.as_deref().unwrap_or("(unavailable)")).into_owned(),
            ),
            detail_pair(
                ui_text("Model", "模型"),
                terminal_text(task.model.as_deref().unwrap_or("unknown")).into_owned(),
            ),
            detail_pair(
                ui_text("Effort", "推理强度"),
                task.effort
                    .as_deref()
                    .map(terminal_text)
                    .map(Cow::into_owned)
                    .unwrap_or_else(|| "provider default".to_owned()),
            ),
            detail_pair(
                ui_text("Controls", "按键"),
                "a approval · Esc/q close · Left/Right task · Up/Down scroll",
            ),
        ];
        if let Some(launch) = &task.launch {
            lines.push(detail_pair(
                "Source attempt",
                terminal_text(&launch.attempt_id).into_owned(),
            ));
            lines.push(detail_pair(
                "Source effect",
                terminal_text(&launch.effect_id).into_owned(),
            ));
        }
        if let Some(terminal) = task
            .terminal_json
            .as_deref()
            .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
        {
            if let Some(summary) = terminal
                .get("summary")
                .or_else(|| terminal.get("reason"))
                .and_then(serde_json::Value::as_str)
            {
                lines.push(detail_heading(ui_text("Result", "结果")));
                append_code(&mut lines, terminal_text(summary).as_ref(), style::body());
            }
            lines.push(detail_pair(
                ui_text("Observed usage", "已记录用量"),
                crate::review::review_usage_summary(
                    terminal.get("usage"),
                    terminal
                        .get("model_requests")
                        .and_then(serde_json::Value::as_u64),
                ),
            ));
        }
        return lines;
    }
    if task.kind == "research" {
        let mut lines = vec![
            detail_heading(ui_text("Background research", "后台研究")),
            detail_pair(ui_text("Task ID", "任务 ID"), task.task_id.clone()),
            detail_pair(ui_text("State", "状态"), task.state.clone()),
            detail_pair(
                ui_text("Child Session", "子会话"),
                terminal_text(task.child_session_id.as_deref().unwrap_or("unknown")).into_owned(),
            ),
            detail_pair(
                ui_text("Objective", "目标"),
                terminal_text(task.objective.as_deref().unwrap_or("(unavailable)")).into_owned(),
            ),
            detail_pair(
                ui_text("Model", "模型"),
                terminal_text(task.model.as_deref().unwrap_or("unknown")).into_owned(),
            ),
            detail_pair(
                ui_text("Effort", "推理强度"),
                task.effort
                    .as_deref()
                    .map(terminal_text)
                    .map(Cow::into_owned)
                    .unwrap_or_else(|| "provider default".to_owned()),
            ),
            detail_pair(
                ui_text("Scope", "范围"),
                "read-only Workspace · max 8 requests · 120 seconds",
            ),
            detail_pair(
                ui_text("Controls", "按键"),
                ui_text(
                    "Esc/q close · Left/Right task · Up/Down scroll",
                    "Esc/q 关闭 · ←/→ 切换任务 · ↑↓ 滚动",
                ),
            ),
        ];
        let terminal = task
            .terminal_json
            .as_deref()
            .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok());
        if let Some(value) = &terminal {
            if let Some(summary) = value.get("summary").and_then(serde_json::Value::as_str) {
                lines.push(detail_heading(ui_text("Summary", "摘要")));
                append_code(&mut lines, terminal_text(summary).as_ref(), style::body());
            }
            if let Some(requests) = value
                .get("model_requests")
                .and_then(serde_json::Value::as_u64)
            {
                lines.push(detail_pair(
                    ui_text("Model requests", "模型请求数"),
                    requests.to_string(),
                ));
            }
            if let Some(calls) = value.get("tool_calls").and_then(serde_json::Value::as_u64) {
                lines.push(detail_pair(
                    ui_text("Tool calls", "工具调用数"),
                    calls.to_string(),
                ));
            }
            if task.state == "outcome_unknown" {
                lines.push(detail_pair(
                    ui_text("Settlement", "结算状态"),
                    "unconfirmed; child Session was not restarted",
                ));
            }
        }
        let usage_summary = match (task.terminal_json.as_ref(), terminal.as_ref()) {
            (None, _) => "unavailable (task is not settled)".to_owned(),
            (Some(_), Some(value)) => crate::review::review_usage_summary(
                value.get("usage"),
                value
                    .get("model_requests")
                    .and_then(serde_json::Value::as_u64),
            ),
            (Some(_), None) => "unavailable (settlement details could not be read)".to_owned(),
        };
        lines.push(detail_pair(
            ui_text("Observed usage", "已记录用量"),
            usage_summary,
        ));
        return lines;
    }
    let terminal_value = task
        .terminal_json
        .as_deref()
        .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok());
    let combined_terminal = output_page.is_some_and(|page| page.combined_terminal)
        || terminal_value
            .as_ref()
            .and_then(|value| value.get("output_mode"))
            .and_then(serde_json::Value::as_str)
            == Some("combined_terminal");
    let controls = if combined_terminal {
        ui_text(
            "Esc/q close · Left/Right task · Up/Down scroll · o output · n/p page · G latest",
            "Esc/q 关闭 · ←/→ 切换任务 · ↑↓ 滚动 · o 输出 · n/p 翻页 · G 最新",
        )
    } else {
        ui_text(
            "Esc/q close · Left/Right task · Up/Down scroll · o output · s stream · n/p page · G latest",
            "Esc/q 关闭 · ←/→ 切换任务 · ↑↓ 滚动 · o 输出 · s 切换输出流 · n/p 翻页 · G 最新",
        )
    };
    let mut lines = vec![
        detail_heading(ui_text("Background task", "后台任务")),
        detail_pair("ID", task.task_id.clone()),
        detail_pair(ui_text("State", "状态"), task.state.clone()),
        detail_pair(ui_text("Ready", "就绪"), task.ready.to_string()),
        detail_pair(
            ui_text("Command", "命令"),
            terminal_text(&task.program).into_owned(),
        ),
        detail_pair(
            ui_text("CWD", "工作目录"),
            terminal_text(task.cwd.as_deref().unwrap_or(".")).into_owned(),
        ),
        detail_pair(
            ui_text("Timeout", "超时"),
            if task.timeout_ms == 0 {
                ui_text("no automatic deadline", "无自动超时").to_owned()
            } else {
                format!("{} ms", task.timeout_ms)
            },
        ),
        detail_pair(ui_text("Controls", "按键"), controls),
    ];
    if combined_terminal {
        lines.push(detail_pair(
            ui_text("Output mode", "输出模式"),
            "combined terminal stream (stdout + stderr)",
        ));
    }
    if let Some(value) = terminal_value {
        if let Some(exit_code) = value.get("exit_code").and_then(serde_json::Value::as_i64) {
            lines.push(detail_pair(
                ui_text("Exit", "退出码"),
                exit_code.to_string(),
            ));
        }
        if combined_terminal {
            lines.push(detail_pair("stderr", "merged into stdout"));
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
            let summary = if unavailable {
                "retained output unavailable".to_owned()
            } else if task.state == "outcome_unknown" {
                "outcome unresolved; output cannot be confirmed".to_owned()
            } else {
                format!("{retained} retained bytes · {omitted} omitted bytes")
            };
            lines.push(detail_pair(*stream, summary));
        }
    }
    if let Some(page_view) = output_page {
        let page = &page_view.page;
        let total_bytes = page.stored_bytes.saturating_add(page.unavailable_bytes);
        let end = page
            .offset
            .saturating_add(u64::try_from(page.bytes.len()).expect("page length fits u64"));
        lines.push(Line::default());
        lines.push(detail_heading("Bounded output"));
        lines.push(detail_pair(
            "Range",
            format!(
                "{} · bytes {}..{} of {} total",
                page_view.stream.as_str(),
                page.offset,
                end,
                total_bytes
            ),
        ));
        if page.unavailable_bytes > 0 {
            let gap_end = page.head_bytes.saturating_add(page.unavailable_bytes);
            lines.push(detail_pair(
                "Gap",
                format!(
                    "bytes {}..{} unavailable ({} bytes)",
                    page.head_bytes, gap_end, page.unavailable_bytes
                ),
            ));
        }
        let page_text = String::from_utf8_lossy(&page.bytes);
        let page_text = if page_text.is_empty() {
            Cow::Borrowed("(empty)")
        } else {
            terminal_text(page_text.as_ref())
        };
        append_code(&mut lines, page_text.as_ref(), style::body());
    }
    lines
}

fn session_inspector_lines(snapshot: &RenderSnapshot) -> Vec<Line<'static>> {
    let mut lines = vec![
        detail_heading(ui_text("Session", "会话")),
        detail_pair("ID", snapshot.view.session_id.as_str()),
        detail_pair(
            ui_text("Revision", "版本"),
            snapshot.view.runtime.revision.0.to_string(),
        ),
        detail_pair(
            ui_text("Cursor", "游标"),
            snapshot.view.cursor.0.to_string(),
        ),
        detail_pair(
            ui_text("Context epoch", "上下文代次"),
            snapshot.view.runtime.context_epoch.0.to_string(),
        ),
        Line::default(),
        detail_heading(ui_text("Configuration", "配置")),
        detail_pair(
            ui_text("Path", "路径"),
            crate::terminal_text::terminal_text(&snapshot.config_path).into_owned(),
        ),
        detail_pair(
            ui_text("Selected by", "选择依据"),
            snapshot.config_source.clone(),
        ),
    ];
    if !snapshot.instruction_status_lines.is_empty() {
        lines.extend([
            Line::default(),
            detail_heading(ui_text("Rules and Skills", "规则和技能")),
        ]);
        lines.extend(
            snapshot
                .instruction_status_lines
                .iter()
                .map(|line| Line::from(crate::terminal_text::terminal_text(line).into_owned())),
        );
    }
    if !snapshot.view.previous_provider_continuations.is_empty()
        && let Some(attempt) = &snapshot.view.current_attempt
    {
        lines.extend([
            Line::default(),
            detail_heading(ui_text("Current attempt", "本次尝试")),
            detail_pair(
                "ID",
                terminal_text(attempt.attempt_id.as_str()).into_owned(),
            ),
            detail_pair(
                ui_text("Outcome", "结果"),
                attempt
                    .outcome
                    .map_or_else(|| "unsettled".to_owned(), |outcome| format!("{outcome:?}")),
            ),
        ]);
    }
    for (heading, attempts) in [
        ("Previous retry", &snapshot.view.previous_provider_retries),
        (
            "Previous continuation",
            &snapshot.view.previous_provider_continuations,
        ),
    ] {
        for attempt in attempts {
            lines.extend([
                Line::default(),
                detail_heading(heading),
                detail_pair(
                    "ID",
                    terminal_text(attempt.attempt_id.as_str()).into_owned(),
                ),
                detail_pair(
                    ui_text("Outcome", "结果"),
                    attempt
                        .outcome
                        .map_or_else(|| "unsettled".to_owned(), |outcome| format!("{outcome:?}")),
                ),
            ]);
            if let Some(speed) = &attempt.actual_speed {
                lines.push(detail_pair("Actual speed", speed.clone()));
            }
            if let Some(tier) = &attempt.actual_service_tier {
                lines.push(detail_pair("Actual service tier", tier.clone()));
            }
            if let Some(cause) = &attempt.terminal_cause {
                lines.push(detail_pair(
                    "Cause",
                    terminal_text(&cause.summary()).into_owned(),
                ));
            }
            if let Some(summary) = attempt.retry_plan_summary() {
                lines.push(detail_pair("Retry", summary));
            }
            append_usage(&mut lines, &attempt.usage);
        }
    }
    if let Some(attempt) = &snapshot.view.current_attempt
        && let Some(cause) = attempt.terminal_cause.as_ref()
    {
        lines.extend([
            Line::default(),
            detail_heading(ui_text("Current attempt", "本次尝试")),
            detail_pair("Cause", terminal_text(&cause.summary()).into_owned()),
            detail_pair(
                ui_text("Guidance", "建议"),
                terminal_text(&snapshot.view.provider_guidance(cause)).into_owned(),
            ),
        ]);
    }
    if let Some(attempt) = &snapshot.view.current_attempt
        && let Some(rejection) = attempt.response_rejection
    {
        lines.extend([
            Line::default(),
            detail_heading(ui_text("Current attempt", "本次尝试")),
        ]);
        if attempt.outcome == Some(crate::ModelAttemptOutcomeView::Completed) {
            lines.push(detail_pair(
                ui_text("Request", "请求"),
                "Provider completed",
            ));
        }
        lines.push(detail_pair(
            ui_text("Local rejection", "本地拒绝原因"),
            crate::view::response_rejection_summary(rejection),
        ));
        lines.push(detail_pair(
            ui_text("Guidance", "建议"),
            crate::view::response_rejection_guidance(rejection),
        ));
    }
    if let Some((summary, guidance)) = snapshot.view.current_dispatch_not_started_details() {
        lines.extend([
            Line::default(),
            detail_heading(ui_text("Current attempt", "本次尝试")),
            detail_pair(
                ui_text("Request", "请求"),
                terminal_text(&summary).into_owned(),
            ),
            detail_pair(ui_text("Guidance", "建议"), guidance),
        ]);
    }
    if let Some(attempt) = &snapshot.view.current_attempt
        && !attempt.diagnostics.is_empty()
    {
        lines.extend([Line::default(), detail_heading("Provider diagnostics")]);
        for diagnostic in &attempt.diagnostics {
            lines.push(detail_pair(
                "Observed",
                crate::terminal_text::terminal_text(&diagnostic.human_summary()).into_owned(),
            ));
        }
    }
    lines.extend([
        Line::default(),
        detail_heading("Provider"),
        detail_pair(
            "Reasoning effort",
            match (
                snapshot.saved_settings.as_ref(),
                snapshot.disclosure.provider.reasoning_effort.as_deref(),
            ) {
                (Some(saved), Some("native default (capability unknown)"))
                    if saved.reasoning_effort.is_none() =>
                {
                    "native default (omitted; capability unknown)".to_owned()
                }
                (Some(saved), Some("native default")) if saved.reasoning_effort.is_none() => {
                    "native default (omitted)".to_owned()
                }
                (_, value) => value.unwrap_or("Not connected by CodePursuit").to_owned(),
            },
        ),
        detail_pair(
            "Loaded config effort",
            crate::terminal_text::single_line_terminal_text(
                crate::model_settings::effort_selection_display(
                    snapshot.loaded_config_settings.reasoning_effort.as_deref(),
                ),
            ),
        ),
    ]);
    if snapshot.saved_settings.as_ref().is_some_and(|saved| {
        saved.reasoning_effort != snapshot.loaded_config_settings.reasoning_effort
    }) {
        lines.push(detail_pair(
            "Effort selection",
            "This Session uses its saved reasoning effort. Use /effort to change the Session setting.",
        ));
    }
    if snapshot.disclosure.provider.kind == "anthropic" {
        if snapshot.disclosure.provider.api_surface == "messages" {
            lines.push(detail_pair(
                "Model images",
                crate::model_settings::image_input_support_display(snapshot.image_input_supported),
            ));
        }
        lines.push(detail_pair(
            "Anthropic thinking",
            snapshot
                .disclosure
                .provider
                .anthropic_thinking
                .clone()
                .unwrap_or_else(|| "default (native; omitted)".to_owned()),
        ));
        lines.push(detail_pair(
            "Loaded config thinking",
            crate::model_settings::anthropic_thinking_selection_display(
                snapshot.loaded_config_settings.anthropic_thinking.as_ref(),
            ),
        ));
        if snapshot.saved_settings.as_ref().is_some_and(|saved| {
            saved.anthropic_thinking != snapshot.loaded_config_settings.anthropic_thinking
        }) {
            lines.push(detail_pair(
                "Thinking selection",
                "This Session uses its saved thinking selection. Use /thinking to change the Session setting.",
            ));
        }
    } else if snapshot.disclosure.provider.kind == "gemini" {
        lines.push(detail_pair(
            "Gemini thinking",
            snapshot
                .disclosure
                .provider
                .gemini_thinking
                .clone()
                .unwrap_or_else(|| "default (native; omitted; capability unknown)".to_owned()),
        ));
        lines.push(detail_pair(
            "Loaded config thinking",
            crate::model_settings::gemini_thinking_selection_display(
                snapshot.loaded_config_settings.gemini_thinking.as_ref(),
            ),
        ));
        if snapshot.saved_settings.as_ref().is_some_and(|saved| {
            saved.gemini_thinking != snapshot.loaded_config_settings.gemini_thinking
        }) {
            lines.push(detail_pair(
                "Thinking selection",
                "This Session uses its saved thinking selection. Use /thinking to change the Session setting.",
            ));
        }
    }
    lines.extend([
        detail_pair(
            "Reply language",
            snapshot
                .saved_settings
                .as_ref()
                .map(|saved| {
                    crate::model_settings::response_language_display(saved.response_language)
                })
                .unwrap_or_else(|| "not loaded".to_owned()),
        ),
        detail_pair(
            "Loaded config language",
            crate::model_settings::response_language_display(
                snapshot.loaded_config_settings.response_language,
            ),
        ),
    ]);
    if snapshot.saved_settings.as_ref().is_some_and(|saved| {
        saved.response_language != snapshot.loaded_config_settings.response_language
    }) {
        lines.push(detail_pair(
            "Language selection",
            "This Session uses its saved reply language. Use /language to change the Session setting.",
        ));
    }
    lines.extend([
        detail_pair(
            ui_text("Model", "模型"),
            format!(
                "{}/{}",
                crate::terminal_text::single_line_terminal_text(&snapshot.disclosure.provider.kind),
                crate::terminal_text::single_line_terminal_text(
                    &snapshot.disclosure.provider.model
                )
            ),
        ),
        detail_pair("Model source", "saved Session settings"),
        detail_pair(
            "Loaded config model",
            crate::terminal_text::single_line_terminal_text(&snapshot.loaded_config_model),
        ),
    ]);
    if snapshot.loaded_config_model != snapshot.disclosure.provider.model {
        lines.push(detail_pair(
            "Model selection",
            "This Session uses its saved model. Use /model ID to change the Session model without changing the configuration.",
        ));
    }
    if snapshot.disclosure.provider.kind == "openai"
        && snapshot.disclosure.provider.api_surface == "responses"
    {
        lines.extend([
            detail_pair(
                "Requested service tier",
                snapshot
                    .saved_settings
                    .as_ref()
                    .and_then(|saved| saved.service_tier.as_deref())
                    .unwrap_or("not specified"),
            ),
            detail_pair("Service tier source", "saved Session settings"),
            detail_pair(
                "Loaded config service tier",
                snapshot
                    .loaded_config_settings
                    .service_tier
                    .as_deref()
                    .unwrap_or("not specified"),
            ),
            detail_pair("Service tier pricing", "https://openai.com/api/pricing/"),
        ]);
        if let Some(attempt) = &snapshot.view.current_attempt {
            lines.push(detail_pair(
                "Actual service tier",
                attempt.service_tier_status(),
            ));
        }
    }
    if snapshot.disclosure.provider.kind == "anthropic" {
        lines.extend([
            detail_pair(
                "Requested speed",
                snapshot
                    .saved_settings
                    .as_ref()
                    .and_then(|saved| saved.anthropic_speed.as_deref())
                    .unwrap_or("not specified"),
            ),
            detail_pair("Speed source", "saved Session settings"),
            detail_pair(
                "Loaded config speed",
                snapshot
                    .loaded_config_settings
                    .anthropic_speed
                    .as_deref()
                    .unwrap_or("not specified"),
            ),
            detail_pair(
                "Speed pricing",
                "https://platform.claude.com/docs/en/about-claude/pricing",
            ),
        ]);
        if let Some(attempt) = &snapshot.view.current_attempt {
            lines.push(detail_pair("Actual speed", attempt.speed_status()));
        }
    }
    lines.extend([
        detail_pair("Effort/thinking source", "saved Session settings"),
        detail_pair("Language source", "saved Session settings"),
        detail_pair(
            "API surface",
            format!(
                "{} ({})",
                crate::terminal_text::single_line_terminal_text(
                    &snapshot.disclosure.provider.api_surface
                ),
                crate::terminal_text::single_line_terminal_text(
                    &snapshot.disclosure.provider.api_revision
                ),
            ),
        ),
        detail_pair(
            "Account profile",
            snapshot.account_profile.as_ref().map_or_else(
                || "not loaded".to_owned(),
                |account| {
                    crate::terminal_text::single_line_terminal_text(
                        &crate::model_settings::account_profile_label(account),
                    )
                },
            ),
        ),
        detail_pair(
            "Endpoint",
            format!(
                "{} · {}",
                snapshot.disclosure.provider.origin,
                snapshot.disclosure.provider.destination_fingerprint
            ),
        ),
        detail_pair(
            "Transport",
            if snapshot.disclosure.provider.transport == "loopback_http" {
                "HTTP loopback (no TLS, no authentication)".to_owned()
            } else {
                "HTTPS with TLS".to_owned()
            },
        ),
        detail_pair(
            "Credential",
            if snapshot.disclosure.credential.presence == "not_required" {
                "not required".to_owned()
            } else {
                format!(
                    "{} ({})",
                    snapshot
                        .disclosure
                        .credential
                        .environment_variable
                        .as_deref()
                        .unwrap_or("none"),
                    snapshot.disclosure.credential.presence
                )
            },
        ),
        Line::default(),
        detail_heading("Workspace"),
        detail_pair(
            "Root",
            snapshot.disclosure.workspace.root.display().to_string(),
        ),
        detail_pair(
            "File discovery",
            "Workspace .gitignore; hidden files included; .git and symlinks excluded",
        ),
        detail_pair("Known paths", "/open previews; /attach explicitly selects"),
        detail_pair(
            "Suggestions",
            "@ inserts path; /attach stages it for send; reopen completion to rescan",
        ),
        detail_pair("Read", snapshot.disclosure.workspace.read_scope.to_string()),
        detail_pair(
            "Managed writes",
            snapshot
                .disclosure
                .workspace
                .managed_mutation_scope
                .to_string(),
        ),
        detail_pair(
            "Process writes",
            snapshot
                .disclosure
                .workspace
                .process_mutation_scope
                .to_string(),
        ),
        detail_pair(
            "Linked root visibility",
            if snapshot.disclosure.workspace.linked_workspaces.is_empty() {
                "none".to_owned()
            } else {
                "selectable per Workspace tool; process roots are explicit per call".to_owned()
            },
        ),
        detail_pair(
            ui_text("Approval", "审批"),
            format!(
                "{} ({})",
                snapshot.disclosure.approval_policy,
                crate::tui::permission_mode_description(snapshot.disclosure.approval_policy)
            ),
        ),
    ]);
    for linked in &snapshot.disclosure.workspace.linked_workspaces {
        lines.push(detail_pair(
            format!("Linked Workspace {}", linked.workspace_id.as_str()),
            terminal_text(&linked.root.display().to_string()).into_owned(),
        ));
        lines.push(detail_pair(
            "Linked instructions",
            linked.instruction_policy.to_owned(),
        ));
        lines.push(detail_pair("Linked Skills", linked.skills.to_owned()));
        lines.push(detail_pair("Linked Hooks", linked.hooks.to_owned()));
    }
    for (id, path) in &snapshot.disclosure.workspace.reference_directories {
        lines.push(detail_pair(
            format!("Reference {id}"),
            format!(
                "{} → /references/{id} (Strong read-only)",
                terminal_text(&path.display().to_string())
            ),
        ));
    }
    if let Some(review) = snapshot.view.permission_review.as_ref() {
        lines.extend([
            Line::default(),
            detail_heading("Automatic permission review"),
            detail_pair(ui_text("Status", "状态"), permission_review_status(review)),
            detail_pair(
                ui_text("Operation", "操作"),
                terminal_text(&review.operation).into_owned(),
            ),
        ]);
        if let Some(reason) = &review.reason {
            lines.push(detail_pair(
                ui_text("Reason", "原因"),
                terminal_text(reason).into_owned(),
            ));
        }
        if !review.usage.is_empty() {
            lines.push(detail_pair(
                ui_text("Reviewer usage", "审核用量"),
                permission_review_usage(review),
            ));
        }
    }
    for root in &snapshot.disclosure.sandbox.read_only_toolchain_roots {
        lines.push(detail_pair(
            "Toolchain/cache (read-only in Strong)",
            root.display().to_string(),
        ));
    }
    if let Some(context) = &snapshot.view.last_context {
        lines.extend([
            Line::default(),
            detail_heading("Context"),
            detail_pair("Dispatch", "latest request only"),
            detail_pair("Compiled bytes", context.compiled_bytes.to_string()),
            detail_pair("Byte fallback", context.budget_bytes.to_string()),
        ]);
        if let Some(assessment) = &context.budget_assessment {
            lines.extend([
                detail_pair(
                    "Estimated input tokens",
                    assessment.estimated_tokens.to_string(),
                ),
                detail_pair(
                    "Estimate source",
                    terminal_text(assessment.estimate_label()).into_owned(),
                ),
                detail_pair("Estimate error", assessment.estimate_error()),
                detail_pair(
                    "Window tokens",
                    assessment
                        .context_window_tokens
                        .map_or_else(|| "unknown".to_owned(), |v| v.to_string()),
                ),
                detail_pair(
                    "Input ceiling",
                    assessment.input_ceiling.map_or_else(
                        || "unknown (byte fallback, check model_limits)".to_owned(),
                        |value| value.to_string(),
                    ),
                ),
                detail_pair(
                    "Input threshold",
                    assessment
                        .input_threshold
                        .map_or_else(|| "unknown".to_owned(), |value| value.to_string()),
                ),
                detail_pair(
                    "Output reserve",
                    assessment
                        .output_reserve
                        .map_or_else(|| "unknown".to_owned(), |value| value.to_string()),
                ),
                detail_pair("Reserve source", assessment.reserve_source.clone()),
            ]);
            lines.push(detail_pair(
                "Limit source",
                assessment
                    .limit_source
                    .clone()
                    .unwrap_or_else(|| "unknown".to_owned()),
            ));
            if let (Some(prefix), Some(local)) = (
                assessment.measured_prefix_tokens,
                assessment.local_estimate_tokens,
            ) {
                lines.push(detail_pair("Measured prefix", format!("{prefix} tokens")));
                lines.push(detail_pair("Local estimate", format!("{local} tokens")));
            }
            if let (Some(request), Some(limit)) =
                (assessment.request_bytes, assessment.transport_limit_bytes)
            {
                lines.push(detail_pair(
                    "Request bytes",
                    format!("{request} of {limit}"),
                ));
                lines.push(detail_pair(
                    "Image limit",
                    format!("{} bytes", assessment.image_limit_bytes),
                ));
                lines.push(detail_pair(
                    "Per text item",
                    format!("{} bytes max", assessment.text_item_limit_bytes),
                ));
                if let Some(text) = assessment.assistant_text_bytes {
                    lines.push(detail_pair("Assistant text", format!("{text} bytes")));
                }
                lines.push(detail_pair(
                    "Response replay",
                    assessment.replay_bytes.map_or_else(
                        || format!("{} bytes max", assessment.replay_limit_bytes),
                        |bytes| format!("{bytes} of {} bytes", assessment.replay_limit_bytes),
                    ),
                ));
            }
            if assessment.opaque_proxy_tokens > 0 {
                lines.push(detail_pair(
                    "Opaque proxy tokens",
                    assessment.opaque_proxy_tokens.to_string(),
                ));
            }
            if assessment.images_unestimated {
                lines.push(detail_pair("Images", "unestimated"));
            }
        }
        if context.image_bytes > 0 {
            lines.push(detail_pair(
                "Raw image bytes",
                context.image_bytes.to_string(),
            ));
        }
        lines.push(detail_pair("Usage scope", "latest request only"));
        append_usage(&mut lines, &context.usage);
    } else if let Some(attempt) = &snapshot.view.current_attempt
        && attempt.attempt_id != crate::rewind::rewind_attempt_id(&snapshot.view.session_id)
    {
        lines.push(Line::default());
        lines.push(detail_heading("Latest request usage"));
        append_usage(&mut lines, &attempt.usage);
    }
    if let Some(usage) = &snapshot.usage_snapshot {
        lines.push(Line::default());
        lines.push(detail_pair(
            "Usage snapshot",
            "captured when opened; close and reopen /status to refresh",
        ));
        for section in usage.sections() {
            lines.push(Line::default());
            lines.push(detail_heading(section.title));
            for row in section.rows {
                lines.push(detail_pair(row.label, row.value));
            }
        }
    }
    if let Some(plan) = &snapshot.view.plan {
        lines.push(Line::default());
        lines.push(detail_heading("Plan"));
        for step in &plan.steps {
            let symbol = match step.status {
                TaskPlanStepStatusView::Pending => "○",
                TaskPlanStepStatusView::InProgress => "●",
                TaskPlanStepStatusView::Completed => "✓",
            };
            lines.push(Line::from(format!("  {symbol} {}", step.description)));
        }
    }
    lines
}

pub(super) fn tool_inspector_lines(
    tool: &ToolView,
    process_live: Option<&ProcessLiveOutput>,
    managed_details: &[ManagedDetail],
) -> Vec<Line<'static>> {
    tool_inspector_lines_with_output(tool, process_live, managed_details, None)
}

fn tool_inspector_lines_with_output(
    tool: &ToolView,
    process_live: Option<&ProcessLiveOutput>,
    managed_details: &[ManagedDetail],
    output_page: Option<&super::super::ToolOutputPageView>,
) -> Vec<Line<'static>> {
    let retained_page = output_page.filter(|page| {
        page.attempt_id == tool.attempt_id && page.tool_call_id == tool.tool_call_id
    });
    if let Some(page) = retained_page {
        let mut lines = Vec::new();
        let image_count = crate::tui::retained_tool_image_count(tool);
        if image_count > 0 {
            lines.push(detail_pair(
                ui_text("Retained images", "保留的图片"),
                format!("{image_count} · v: view"),
            ));
        }
        let result = tool.outcome.as_ref().and_then(|outcome| match outcome {
            CanonicalToolOutcome::Effect(effect) => effect.result.as_ref(),
            _ => None,
        });
        if crate::tool_output::is_process(tool)
            && let Some(result) = result
            && let ToolResultContent::Json(json) = result.content()
        {
            let value: serde_json::Value =
                serde_json::from_str(json).expect("committed process JSON remains valid");
            if let Some(gap) = crate::tool_output::capture_gap(&value, page.stream.as_str()) {
                lines.push(detail_pair("Capture", terminal_text(&gap).into_owned()));
            }
        }
        append_retained_output_page(&mut lines, page);
        if tool
            .approval
            .as_ref()
            .is_some_and(|approval| approval.rejection_note.is_some())
        {
            append_approval_details(&mut lines, tool);
        }
        return lines;
    }

    let state_line = if crate::tool_output::is_background_verification(tool) {
        let state = if tool.state == crate::ToolViewState::Succeeded {
            "accepted"
        } else {
            tool_state_label(tool.state)
        };
        detail_pair(ui_text("Launch state", "启动状态"), state)
    } else {
        detail_pair(ui_text("State", "状态"), tool_state_label(tool.state))
    };
    let mut lines = vec![
        detail_heading(ui_text("Tool", "工具")),
        detail_pair(ui_text("Operation", "操作"), tool.operation.clone()),
        state_line,
        detail_pair(
            ui_text("Principal", "执行主体"),
            format!(
                "{}/{}",
                principal_kind_label(tool.principal_kind),
                tool.principal_id
            ),
        ),
        detail_pair(ui_text("Intent", "操作意图"), tool.intent_digest.clone()),
    ];
    append_approval_details(&mut lines, tool);
    lines.push(Line::default());
    lines.push(detail_heading(ui_text("Outcome", "结果")));
    if crate::tool_output::is_process(tool)
        && tool.outcome.as_ref().is_some_and(|outcome| match outcome {
            CanonicalToolOutcome::Effect(effect) => effect
                .result
                .as_ref()
                .is_some_and(|result| !result.output_references().is_empty()),
            _ => false,
        })
    {
        lines.push(detail_pair(
            ui_text("Retained output", "保留的输出"),
            "o: open/close · n/p: next/previous range · s: stream",
        ));
    }
    let image_count = crate::tui::retained_tool_image_count(tool);
    if image_count > 0 {
        lines.push(detail_pair(
            ui_text("Retained images", "保留的图片"),
            format!("{image_count} · v: view"),
        ));
    }
    append_outcome(&mut lines, tool);
    lines.push(Line::default());
    lines.push(detail_heading(ui_text("Request", "请求")));
    append_code(&mut lines, &detail_arguments(tool), style::emphasis());
    lines.extend([
        detail_pair(ui_text("Risk", "风险"), display_risk(tool)),
        detail_pair("Resources", joined_or_none(&tool.resources)),
        if crate::tool_output::is_process(tool) {
            Line::from(crate::view::process_scope_label(&tool.resources))
        } else {
            detail_pair(
                ui_text("Egress", "外发目标"),
                joined_or_none(&tool.egress_destinations),
            )
        },
    ]);
    if !tool.effects.is_empty() {
        lines.push(Line::default());
        lines.push(detail_heading("Effects"));
        for effect in &tool.effects {
            lines.push(detail_pair(
                effect.effect_id.as_str(),
                recovery_label(effect.recovery),
            ));
        }
    }
    if let Some(output) = process_live.filter(|output| {
        matches!(
            &output.owner,
            crate::owner::ProcessOutputOwner::Tool(tool_call_id)
                if tool_call_id == &tool.tool_call_id
        )
    }) {
        lines.push(Line::default());
        lines.push(detail_heading(ui_text(
            "Live process output",
            "实时进程输出",
        )));
        if output.stdout_omitted_bytes > 0 || output.stderr_omitted_bytes > 0 {
            lines.push(detail_pair(
                ui_text("Omitted bytes", "省略字节数"),
                (output.stdout_omitted_bytes + output.stderr_omitted_bytes).to_string(),
            ));
        }
        append_code(&mut lines, &output.stdout, style::body());
        append_code(&mut lines, &output.stderr, style::error());
    }

    for detail in managed_details.iter().filter(|detail| detail.matches(tool)) {
        lines.push(Line::default());
        lines.push(detail_heading(ui_text("Managed diff", "受管文件差异")));
        for line in &detail.lines {
            lines.push(diff_line(line));
        }
    }
    lines
}

fn append_approval_details(lines: &mut Vec<Line<'static>>, tool: &ToolView) {
    let Some(approval) = &tool.approval else {
        return;
    };
    lines.push(Line::default());
    lines.push(detail_heading(ui_text("Approval", "审批")));
    let decision = match approval.decision {
        Some(codepursuit_protocol::ApprovalDecision::AllowOnce) => "allow_once",
        Some(codepursuit_protocol::ApprovalDecision::Deny) => "deny",
        Some(codepursuit_protocol::ApprovalDecision::StandingGrant) => "standing_grant",
        None => "pending",
    };
    lines.push(detail_pair(ui_text("Decision", "审批决定"), decision));
    if let Some(rule_id) = &approval.permission_rule_id {
        lines.push(detail_pair(
            ui_text("Permission rule", "权限规则"),
            format!("exact-call rule {}", terminal_text(rule_id)),
        ));
    }
    if let Some(note) = &approval.rejection_note {
        lines.push(detail_heading(ui_text("Rejection note", "拒绝理由")));
        let note = terminal_text(note);
        append_code(lines, note.as_ref(), style::body());
    }
}

fn append_retained_output_page(
    lines: &mut Vec<Line<'static>>,
    page_view: &super::super::ToolOutputPageView,
) {
    let page = &page_view.page;
    let end = page
        .offset
        .saturating_add(u64::try_from(page.bytes.len()).expect("page length fits u64"));
    lines.push(detail_heading("Retained output page"));
    lines.push(detail_pair(
        "Range",
        format!(
            "{} · bytes {}..{} of {}",
            page_view.stream.as_str(),
            page.offset,
            end,
            page.stored_bytes
        ),
    ));
    if page.unavailable_bytes > 0 {
        lines.push(detail_pair(
            "Gap",
            format!(
                "Original bytes {}..{} unavailable · retained tail starts at offset {}",
                page.head_bytes,
                page.head_bytes + page.unavailable_bytes,
                page.head_bytes
            ),
        ));
    }
    lines.push(detail_pair(
        "Paging",
        "n: next · p: previous · s: stream · PgUp/PgDn: scroll · Up/Down: line",
    ));
    lines.push(detail_heading("Page bytes"));

    let boundary = page.head_bytes;
    let spans_gap = page.unavailable_bytes > 0 && page.offset <= boundary && end > boundary;
    let starts_after_gap = page.unavailable_bytes > 0 && page.offset > boundary;
    if spans_gap {
        let split = usize::try_from(boundary - page.offset).expect("page range fits usize");
        append_retained_page_bytes(lines, &page.bytes[..split]);
        lines.push(detail_pair(
            "Missing",
            format!(
                "… {} bytes unavailable at retained byte {} …",
                page.unavailable_bytes, boundary
            ),
        ));
        append_retained_page_bytes(lines, &page.bytes[split..]);
    } else {
        if starts_after_gap {
            lines.push(detail_pair(
                "Missing",
                format!(
                    "… {} bytes unavailable before retained byte {} …",
                    page.unavailable_bytes, page.offset
                ),
            ));
        }
        append_retained_page_bytes(lines, &page.bytes);
    }
}

fn append_retained_page_bytes(lines: &mut Vec<Line<'static>>, bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    let escaped = terminal_text(text.as_ref());
    append_code(
        lines,
        if escaped.is_empty() {
            "(empty)"
        } else {
            escaped.as_ref()
        },
        style::body(),
    );
}

fn append_outcome(lines: &mut Vec<Line<'static>>, tool: &ToolView) {
    let Some(outcome) = tool.outcome.as_ref() else {
        lines.push(detail_pair(ui_text("Status", "状态"), "pending"));
        return;
    };
    match outcome {
        CanonicalToolOutcome::Effect(effect) => {
            lines.push(detail_pair(
                effect.effect_id.as_str(),
                effect_outcome_label(effect.outcome),
            ));
            if let Some(result) = &effect.result {
                append_result(lines, tool, result);
            }
        }
        CanonicalToolOutcome::Effects(effects) => {
            for effect in effects.effects() {
                match effect {
                    EffectDisposition::Observed(effect) => {
                        lines.push(detail_pair(
                            effect.effect_id.as_str(),
                            effect_outcome_label(effect.outcome),
                        ));
                        if let Some(result) = &effect.result {
                            append_result(lines, tool, result);
                        }
                    }
                    EffectDisposition::NotExecuted(effect) => {
                        lines.push(detail_pair(
                            effect.effect_id.as_str(),
                            ui_text("not executed", "未执行"),
                        ));
                    }
                }
            }
        }
        CanonicalToolOutcome::NotExecuted(outcome) => {
            let reason = match &outcome.reason {
                ToolNotExecutedReason::AuthorizationDenied => {
                    ui_text("authorization denied", "未获授权")
                }
                ToolNotExecutedReason::ApprovalDenied => ui_text("approval denied", "审批已拒绝"),
                ToolNotExecutedReason::InterruptedBeforeStart => {
                    ui_text("interrupted before start", "启动前已中断")
                }
                ToolNotExecutedReason::ProposalRejected { message } => message.as_str(),
            };
            lines.push(detail_pair(ui_text("Status", "状态"), reason));
        }
    }
}

fn append_result(lines: &mut Vec<Line<'static>>, tool: &ToolView, result: &ToolResult) {
    if result.sensitivity() == ToolResultSensitivity::Sensitive {
        lines.push(detail_pair(
            ui_text("Result", "结果"),
            "sensitive content withheld",
        ));
        return;
    }
    let boundary = match result.injection_boundary() {
        ToolResultInjectionBoundary::ToolOutput => "tool output",
        ToolResultInjectionBoundary::UntrustedExternal => "untrusted external",
    };
    lines.push(detail_pair("Boundary", boundary));
    if crate::tool_output::is_output_read(tool) {
        let ToolResultContent::Json(json) = result.content() else {
            unreachable!("builtin process.output.read results are JSON")
        };
        let value: serde_json::Value =
            serde_json::from_str(json).expect("committed process.output.read JSON remains valid");
        if let Some(error) = value.get("error").and_then(serde_json::Value::as_str) {
            lines.push(detail_pair(ui_text("Error", "错误"), error));
            if let Some(detail) = value.get("detail").and_then(serde_json::Value::as_str) {
                lines.push(detail_pair("Detail", detail));
            }
            return;
        }
        for key in [
            "offset",
            "stored_bytes",
            "head_bytes",
            "unavailable_bytes",
            "next_offset",
        ] {
            if let Some(value) = value.get(key) {
                lines.push(detail_pair(
                    key,
                    value
                        .as_u64()
                        .map_or_else(|| "end".to_owned(), |value| value.to_string()),
                ));
            }
        }
        lines.push(detail_heading("bytes"));
        let bytes = value["bytes"]
            .as_str()
            .expect("process.output.read bytes are text");
        let escaped = terminal_text(bytes);
        append_code(
            lines,
            if escaped.is_empty() {
                "(empty)"
            } else {
                escaped.as_ref()
            },
            style::body(),
        );
        return;
    }
    if crate::tool_output::is_process(tool) {
        let ToolResultContent::Json(json) = result.content() else {
            append_code(
                lines,
                &terminal_text(result.content().as_str()),
                style::body(),
            );
            return;
        };
        let value: serde_json::Value =
            serde_json::from_str(json).expect("committed process JSON remains valid");
        if let Some(launch) = crate::tool_output::background_launch(tool, &value) {
            let Some(state) = launch.state else {
                append_code(lines, &terminal_text(json), style::body());
                return;
            };
            if let Some(task_id) = launch.task_id {
                lines.push(detail_pair(
                    ui_text("Task", "任务"),
                    terminal_text(task_id).into_owned(),
                ));
            }
            let label = if launch.verification {
                "State at launch"
            } else {
                "State"
            };
            lines.push(detail_pair(label, terminal_text(state).into_owned()));
            if let Some(error) = launch.error {
                lines.push(detail_pair(
                    ui_text("Error", "错误"),
                    terminal_text(error).into_owned(),
                ));
            }
            if let Some(detail) = launch.detail {
                lines.push(detail_pair("Detail", terminal_text(detail).into_owned()));
            }
            if let Some(timeout_ms) = value.get("timeout_ms").and_then(serde_json::Value::as_u64) {
                lines.push(detail_pair(
                    ui_text("Timeout", "超时"),
                    if timeout_ms == 0 {
                        ui_text("no automatic deadline", "无自动超时").to_owned()
                    } else {
                        format!("{timeout_ms}ms")
                    },
                ));
            }
            return;
        }
        for (stream, stream_style) in [("stdout", style::body()), ("stderr", style::error())] {
            lines.push(detail_heading(stream));
            let text = value[stream]
                .as_str()
                .expect("process output streams are text");
            append_code(
                lines,
                if text.is_empty() { "(empty)" } else { text },
                stream_style,
            );
        }
        for (key, value) in value
            .as_object()
            .expect("a process result is a JSON object")
        {
            if !matches!(key.as_str(), "stdout" | "stderr") {
                lines.push(detail_pair(
                    key,
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned),
                ));
            }
        }
        return;
    }
    let content = match result.content() {
        ToolResultContent::Text(text) => Cow::Borrowed(text.as_str()),
        ToolResultContent::Json(json) => Cow::Owned(pretty_json(json)),
    };
    append_code(lines, &content, style::body());
}

fn append_code(lines: &mut Vec<Line<'static>>, content: &str, content_style: Style) {
    for line in content.lines() {
        lines.push(Line::from(vec![
            Span::styled("  │ ", style::muted()),
            Span::styled(line.to_owned(), content_style),
        ]));
    }
}

fn diff_line(line: &str) -> Line<'static> {
    let style = if line.starts_with("+++") || line.starts_with("---") {
        style::emphasis()
    } else if line.starts_with('+') {
        style::added()
    } else if line.starts_with('-') {
        style::removed()
    } else if line.starts_with("@@") {
        style::emphasis()
    } else {
        style::body()
    };
    Line::from(Span::styled(format!("  {line}"), style)).style(style)
}

fn detail_heading(text: &str) -> Line<'static> {
    Line::from(Span::styled(text.to_owned(), style::emphasis()))
}

fn detail_pair(label: impl Into<String>, value: impl Into<String>) -> Line<'static> {
    let label = label.into();
    let gap = 16_usize.saturating_sub(label.width()).max(1);
    Line::from(vec![
        Span::styled(
            format!("  {label}{:gap$}", ""),
            style::body().add_modifier(Modifier::BOLD),
        ),
        Span::styled(value.into(), style::body()),
    ])
}

fn append_usage(lines: &mut Vec<Line<'static>>, usage: &[ProviderUsageView]) {
    let Some(usage) = latest_final_usage(usage).or_else(|| usage.last()) else {
        lines.push(detail_pair("Counters", "no usage recorded"));
        return;
    };
    let source = match usage.source {
        UsageSourceView::ProviderReported => "provider-reported",
        UsageSourceView::LocalEstimate => "local estimate",
    };
    lines.push(detail_pair(ui_text("Source", "来源"), source));
    lines.push(detail_pair(
        "Finality",
        match usage.finality {
            UsageFinalityView::Provisional => "provisional",
            UsageFinalityView::Final => "final",
        },
    ));
    for (label, value) in [
        ("Input tokens", usage.input_tokens),
        ("Output tokens", usage.output_tokens),
        ("Cache creation", usage.cache_creation_input_tokens),
        ("Cache read", usage.cached_input_tokens),
        ("Reasoning", usage.reasoning_tokens),
        ("Total tokens", usage.total_tokens),
    ] {
        if let Some(value) = value {
            lines.push(detail_pair(label, value.to_string()));
        }
    }
}

pub(super) fn latest_final_usage(usage: &[ProviderUsageView]) -> Option<&ProviderUsageView> {
    usage
        .iter()
        .rev()
        .find(|usage| usage.finality == UsageFinalityView::Final)
}

fn joined_or_none(values: &[String]) -> String {
    if values.is_empty() {
        "none".to_owned()
    } else {
        values.join(", ")
    }
}

fn tool_item_indexes(items: &[ProductViewItem]) -> Vec<usize> {
    items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            matches!(
                &item.content,
                ProductViewContent::Tool(_) | ProductViewContent::ToolRejected { .. }
            )
            .then_some(index)
        })
        .collect()
}

fn principal_kind_label(kind: ToolPrincipalKindView) -> &'static str {
    match kind {
        ToolPrincipalKindView::Builtin => "builtin",
        ToolPrincipalKindView::Skill => "skill",
        ToolPrincipalKindView::Hook => "hook",
        ToolPrincipalKindView::Mcp => "mcp",
        ToolPrincipalKindView::Lsp => "lsp",
        ToolPrincipalKindView::RuntimeSubagent => "runtime subagent",
    }
}

fn recovery_label(recovery: EffectRecoveryView) -> &'static str {
    match recovery {
        EffectRecoveryView::SafeRetry => ui_text("safe retry", "可安全重试"),
        EffectRecoveryView::RetryWithIdempotencyKey => {
            ui_text("idempotent retry", "使用幂等键重试")
        }
        EffectRecoveryView::ReconcileBeforeRetry => {
            ui_text("reconcile before retry", "重试前先核对实际结果")
        }
        EffectRecoveryView::ManualRecovery => ui_text("manual recovery", "手动恢复"),
    }
}

fn effect_outcome_label(outcome: EffectOutcome) -> &'static str {
    match outcome {
        EffectOutcome::Applied => ui_text("applied", "已应用"),
        EffectOutcome::Cancelled => ui_text("cancelled", "已取消"),
        EffectOutcome::TimedOut => ui_text("timed out", "已超时"),
        EffectOutcome::Failed => ui_text("failed", "失败"),
        EffectOutcome::OutcomeUnknown => ui_text("outcome unknown", "结果未知"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interface::ApprovalSnapshot;
    use crate::{
        AttemptView, ModelAttemptOutcomeView, ProviderFailureClassView, ProviderTerminalCauseView,
        ToolEffectView, ToolPrincipalKindView, ToolViewState,
    };
    use codepursuit_protocol::{
        EffectId, EffectToolOutcome, ModelAttemptId, ToolCallId, ToolImageReference, TurnId,
    };
    use codepursuit_storage::ToolOutputPage;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn detail_pair_separates_values_after_long_labels() {
        assert_eq!(
            detail_pair("Source", "provider-reported").to_string(),
            "  Source          provider-reported"
        );
        assert_eq!(detail_pair("操作", "").width(), 18);
        assert_eq!(
            detail_pair("Provider-final usage", "2/4 attempts").to_string(),
            "  Provider-final usage 2/4 attempts"
        );
    }

    #[test]
    fn tool_details_show_retained_image_count_and_view_key() {
        let reference = ToolImageReference {
            digest: "a".repeat(64),
            size_bytes: 128,
            media_type: "image/png".to_owned(),
        };
        let result = ToolResult::text(
            "preview result",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap()
        .with_image_references(vec![reference])
        .unwrap();
        let lines = tool_inspector_lines_with_output(&tool(Some(result)), None, &[], None);
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");

        assert!(text.contains("Retained images"), "{text}");
        assert!(text.contains("1 · v: view"), "{text}");
    }

    #[test]
    fn session_inspector_shows_previous_continuations_and_retry_usage() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        let attempt = |id, outcome, tokens| AttemptView {
            actual_service_tier: None,
            actual_speed: None,
            attempt_id: ModelAttemptId::new(id).unwrap(),
            outcome: Some(outcome),
            terminal_cause: (outcome == ModelAttemptOutcomeView::Incomplete).then(|| {
                ProviderTerminalCauseView::Incomplete {
                    reason: "continuation".to_owned(),
                }
            }),
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            dispatch_not_started: None,
            response_rejection: None,
            usage: vec![ProviderUsageView {
                source: UsageSourceView::ProviderReported,
                finality: UsageFinalityView::Final,
                input_tokens: Some(3),
                output_tokens: Some(tokens),
                cache_creation_input_tokens: Some(2),
                cached_input_tokens: Some(1),
                reasoning_tokens: None,
                total_tokens: None,
            }],
            diagnostics: Vec::new(),
        };
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.previous_provider_continuations = vec![
            attempt("hop-one", ModelAttemptOutcomeView::Incomplete, 20),
            attempt("hop-two", ModelAttemptOutcomeView::Completed, 5),
        ];
        view.previous_provider_retries =
            vec![attempt("hop-retry", ModelAttemptOutcomeView::Failed, 2)];
        view.current_attempt = Some(attempt("after-tool", ModelAttemptOutcomeView::Completed, 4));
        view.last_context = None;
        let text = session_inspector_lines(&snapshot)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for expected in [
            "Previous continuation",
            "hop-one",
            "hop-two",
            "Incomplete",
            "Completed",
            "incomplete: continuation",
            "Previous retry",
            "hop-retry",
            "after-tool",
            "Output tokens   20",
            "Output tokens   5",
            "Output tokens   2",
            "Output tokens   4",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        assert!(
            text.lines()
                .any(|line| line.contains("Cache creation") && line.ends_with('2')),
            "{text}"
        );
        assert!(
            text.lines()
                .any(|line| line.contains("Cache read") && line.ends_with('1')),
            "{text}"
        );
        assert_eq!(text.matches("hop-retry").count(), 1, "{text}");
    }

    #[test]
    fn session_inspector_omits_latest_usage_for_rewind_local_attempt() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        let attempt_id = crate::rewind::rewind_attempt_id(&snapshot.view.session_id);
        std::sync::Arc::make_mut(&mut snapshot.view).current_attempt = Some(AttemptView {
            actual_service_tier: None,
            actual_speed: None,
            attempt_id,
            outcome: None,
            terminal_cause: None,
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            dispatch_not_started: None,
            response_rejection: None,
            usage: Vec::new(),
            diagnostics: Vec::new(),
        });
        snapshot.inspector = Some(InspectorTarget::Session);

        let lines = session_inspector_lines(&snapshot);
        assert!(
            !lines
                .iter()
                .any(|line| { line.to_string().contains("Latest request usage") })
        );
    }

    #[test]
    fn session_inspector_labels_context_estimate_source_and_empty_usage() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        for (source, expected_source, expected_error) in [
            (
                Some("local_request_heuristic"),
                "Local request heuristic",
                "uncalibrated",
            ),
            (
                Some("provider_input_plus_delta"),
                "Measured input + estimated additions",
                "-25 tokens (-50.0%)",
            ),
            (None, "unknown", "unknown"),
        ] {
            std::sync::Arc::make_mut(&mut snapshot.view).last_context =
                Some(crate::ContextWindowView {
                    attempt_id: ModelAttemptId::new("estimate-attempt").unwrap(),
                    kind: crate::ContextDispatchKindView::Turn,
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
                            .then_some(50),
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
            let lines = session_inspector_lines(&snapshot);
            let text = lines
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                text.lines().any(|line| line.contains("Estimate source")
                    && line.ends_with(expected_source)),
                "{text}"
            );
            assert!(
                text.lines()
                    .any(|line| line.contains("Estimate error") && line.ends_with(expected_error)),
                "{text}"
            );
            assert!(
                text.lines()
                    .any(|line| line.contains("Output reserve") && line.ends_with("10")),
                "{text}"
            );
            assert!(text.contains("125 of 1000"), "{text}");
            assert!(text.contains("81 of 262144 bytes"), "{text}");
            assert!(text.contains("no usage recorded"), "{text}");
        }
    }

    #[test]
    fn session_inspector_separates_requested_and_reported_service_tier() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        let disclosure = std::sync::Arc::make_mut(&mut snapshot.disclosure);
        disclosure.provider.kind = "openai".to_owned();
        disclosure.provider.api_surface = "responses".to_owned();
        snapshot.loaded_config_settings.service_tier = Some("flex".to_owned());
        let mut saved = snapshot.loaded_config_settings.clone();
        saved.service_tier = Some("priority".to_owned());
        snapshot.saved_settings = Some(saved);
        std::sync::Arc::make_mut(&mut snapshot.view).current_attempt = Some(crate::AttemptView {
            actual_service_tier: Some("default".to_owned()),
            actual_speed: None,
            attempt_id: codepursuit_protocol::ModelAttemptId::new("tier-attempt").unwrap(),
            outcome: Some(crate::ModelAttemptOutcomeView::Completed),
            terminal_cause: None,
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            response_rejection: None,
            dispatch_not_started: None,
            usage: Vec::new(),
            diagnostics: Vec::new(),
        });
        let render = |snapshot: &RenderSnapshot| {
            session_inspector_lines(snapshot)
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let screen = render(&snapshot);
        for (label, value) in [
            ("Requested service tier", "priority"),
            ("Loaded config service tier", "flex"),
            ("Actual service tier", "default"),
            ("Service tier pricing", "https://openai.com/api/pricing/"),
        ] {
            assert!(
                screen
                    .lines()
                    .any(|line| line.contains(label) && line.contains(value)),
                "{screen}"
            );
        }
        std::sync::Arc::make_mut(&mut snapshot.view)
            .current_attempt
            .as_mut()
            .unwrap()
            .actual_service_tier = None;
        assert!(
            render(&snapshot)
                .lines()
                .any(|line| line.contains("Actual service tier") && line.contains("not reported"))
        );
        std::sync::Arc::make_mut(&mut snapshot.view)
            .current_attempt
            .as_mut()
            .unwrap()
            .dispatch_not_started = Some(crate::DispatchNotStartedView {
            reason: "missing credential".to_owned(),
            truncated: false,
        });
        assert!(
            render(&snapshot)
                .lines()
                .any(|line| line.contains("Actual service tier") && line.contains("not sent"))
        );
    }

    #[test]
    fn session_inspector_separates_requested_and_reported_speed() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        let disclosure = std::sync::Arc::make_mut(&mut snapshot.disclosure);
        disclosure.provider.kind = "anthropic".to_owned();
        disclosure.provider.api_surface = "messages".to_owned();
        snapshot.loaded_config_settings.anthropic_speed = Some("standard".to_owned());
        let mut saved = snapshot.loaded_config_settings.clone();
        saved.anthropic_speed = Some("fast".to_owned());
        snapshot.saved_settings = Some(saved);
        std::sync::Arc::make_mut(&mut snapshot.view).current_attempt = Some(crate::AttemptView {
            actual_service_tier: None,
            actual_speed: Some("standard".to_owned()),
            attempt_id: codepursuit_protocol::ModelAttemptId::new("speed-attempt").unwrap(),
            outcome: Some(crate::ModelAttemptOutcomeView::Completed),
            terminal_cause: None,
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            response_rejection: None,
            dispatch_not_started: None,
            usage: Vec::new(),
            diagnostics: Vec::new(),
        });
        let render = |snapshot: &RenderSnapshot| {
            session_inspector_lines(snapshot)
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let screen = render(&snapshot);
        for (label, value) in [
            ("Requested speed", "fast"),
            ("Loaded config speed", "standard"),
            ("Actual speed", "standard"),
            (
                "Speed pricing",
                "https://platform.claude.com/docs/en/about-claude/pricing",
            ),
        ] {
            assert!(
                screen
                    .lines()
                    .any(|line| line.contains(label) && line.contains(value)),
                "{screen}"
            );
        }
        std::sync::Arc::make_mut(&mut snapshot.view)
            .current_attempt
            .as_mut()
            .unwrap()
            .actual_speed = None;
        assert!(
            render(&snapshot)
                .lines()
                .any(|line| line.contains("Actual speed") && line.contains("not reported"))
        );
        std::sync::Arc::make_mut(&mut snapshot.view)
            .current_attempt
            .as_mut()
            .unwrap()
            .dispatch_not_started = Some(crate::DispatchNotStartedView {
            reason: "missing credential".to_owned(),
            truncated: false,
        });
        assert!(
            render(&snapshot)
                .lines()
                .any(|line| line.contains("Actual speed") && line.contains("not sent"))
        );
    }

    #[test]
    fn session_inspector_shows_local_config_and_current_descriptor_source() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        snapshot.config_path = "/home/user/project/.config/codepursuit/config.json".to_owned();
        snapshot.config_source = "nearest private Workspace config".to_owned();
        std::sync::Arc::make_mut(&mut snapshot.disclosure)
            .workspace
            .linked_workspaces = vec![crate::InvocationLinkedWorkspaceDisclosure {
            workspace_id: codepursuit_protocol::WorkspaceId::new("worker").unwrap(),
            root: "/home/user/worker".into(),
            instruction_policy: "inactive; primary instructions only",
            skills: "not discovered or activated",
            hooks: "not configured or activated",
        }];
        snapshot.inspector = Some(InspectorTarget::Session);

        let lines = session_inspector_lines(&snapshot)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();
        let text = lines.join("\n");
        assert!(
            text.contains("/home/user/project/.config/codepursuit/config.json"),
            "{text}"
        );
        assert!(text.contains("nearest private Workspace config"), "{text}");
        assert!(text.contains("Linked Workspace worker"), "{text}");
        assert!(text.contains("/home/user/worker"), "{text}");
        assert!(text.contains("not discovered or activated"), "{text}");
        assert!(text.contains("not configured or activated"), "{text}");
        assert!(
            lines.iter().any(|line| {
                line.contains("Model source") && line.contains("saved Session settings")
            }),
            "{text}"
        );
        assert!(
            lines.iter().any(|line| {
                line.contains("Effort/thinking source") && line.contains("saved Session settings")
            }),
            "{text}"
        );
        assert!(
            lines.iter().any(|line| {
                line.contains("Suggestions") && line.contains("stages it for send")
            }),
            "{text}"
        );
        assert!(
            text.contains(&snapshot.disclosure.workspace.root.display().to_string()),
            "{text}"
        );
    }

    #[test]
    fn session_inspector_explains_only_a_different_loaded_model() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        snapshot.loaded_config_model = "configured-model".to_owned();
        std::sync::Arc::make_mut(&mut snapshot.disclosure)
            .provider
            .model = "saved-model".to_owned();

        let text = session_inspector_lines(&snapshot)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("openai/saved-model"), "{text}");
        assert!(
            text.contains("Loaded config model configured-model"),
            "{text}"
        );
        assert!(text.contains("This Session uses its saved model"), "{text}");
        assert!(text.contains("/model ID"), "{text}");
        assert!(
            text.contains("without changing the configuration"),
            "{text}"
        );

        std::sync::Arc::make_mut(&mut snapshot.disclosure)
            .provider
            .model = "configured-model".to_owned();
        let text = session_inspector_lines(&snapshot)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("Loaded config model configured-model"),
            "{text}"
        );
        assert!(
            !text.contains("This Session uses its saved model"),
            "{text}"
        );

        snapshot.loaded_config_model = "configured\u{1b}[31m\nmodel".to_owned();
        let text = session_inspector_lines(&snapshot)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("configured\\u{001B}[31m\\nmodel"), "{text}");
        assert!(!text.contains('\u{1b}'), "{text}");
    }

    #[test]
    fn session_inspector_compares_native_choices_before_capability_labels() {
        use crate::response_language::ResponseLanguage;
        use codepursuit_storage::{AnthropicThinkingSelection, GeminiThinkingSelection};

        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        snapshot.loaded_config_settings.reasoning_effort = Some("future-level".to_owned());
        snapshot.loaded_config_settings.anthropic_thinking =
            Some(AnthropicThinkingSelection::new("enabled", Some(2048)).unwrap());
        snapshot.loaded_config_settings.response_language = ResponseLanguage::Chinese;
        snapshot.saved_settings = Some(snapshot.loaded_config_settings.clone());
        snapshot.account_profile =
            Some(codepursuit_core::AccountProfileIdentity::profile("anonymous").unwrap());
        let provider = &mut std::sync::Arc::make_mut(&mut snapshot.disclosure).provider;
        provider.kind = "anthropic".to_owned();
        provider.api_surface = "messages".to_owned();
        provider.api_revision = "fixture-v1".to_owned();
        provider.reasoning_effort =
            Some("configured future-level (support unconfirmed)".to_owned());
        provider.anthropic_thinking = Some("enabled 2048 (unknown)".to_owned());
        let render = |snapshot: &RenderSnapshot| {
            session_inspector_lines(snapshot)
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let text = render(&snapshot);
        assert!(
            text.contains("configured future-level (support unconfirmed)"),
            "{text}"
        );
        assert!(text.contains("enabled 2048 (unknown)"), "{text}");
        assert!(text.contains("Loaded config effort future-level"), "{text}");
        assert!(
            text.contains("Loaded config thinking enabled 2048"),
            "{text}"
        );
        assert!(text.contains("Loaded config language 中文 (zh)"), "{text}");
        assert!(text.contains("messages (fixture-v1)"), "{text}");
        assert!(
            text.contains("Account profile profile: anonymous"),
            "{text}"
        );
        assert!(!text.contains("Effort selection"), "{text}");
        assert!(!text.contains("Thinking selection"), "{text}");
        assert!(!text.contains("Language selection"), "{text}");

        let saved = snapshot.saved_settings.as_mut().unwrap();
        saved.reasoning_effort = None;
        saved.anthropic_thinking = None;
        saved.response_language = ResponseLanguage::English;
        let provider = &mut std::sync::Arc::make_mut(&mut snapshot.disclosure).provider;
        provider.reasoning_effort = Some("native default (capability unknown)".to_owned());
        provider.anthropic_thinking =
            Some("default (native; omitted; enabled: unknown)".to_owned());
        let text = render(&snapshot);
        assert!(
            text.contains("native default (omitted; capability unknown)"),
            "{text}"
        );
        assert!(text.contains("Use /effort"), "{text}");
        assert!(text.contains("Use /thinking"), "{text}");
        assert!(text.contains("Use /language"), "{text}");

        let provider = &mut std::sync::Arc::make_mut(&mut snapshot.disclosure).provider;
        provider.kind = "gemini".to_owned();
        provider.api_surface = "generate_content".to_owned();
        snapshot.loaded_config_settings.gemini_thinking =
            Some(GeminiThinkingSelection::budget(0).unwrap());
        snapshot.account_profile = Some(codepursuit_core::AccountProfileIdentity::Anonymous);
        for (choice, expected, differs) in [
            (None, "default (native; omitted; capability unknown)", true),
            (Some(0), "budget 0 (support unconfirmed)", false),
            (Some(-1), "budget -1 (support unconfirmed)", true),
        ] {
            snapshot.saved_settings.as_mut().unwrap().gemini_thinking =
                choice.map(|budget| GeminiThinkingSelection::budget(budget).unwrap());
            std::sync::Arc::make_mut(&mut snapshot.disclosure)
                .provider
                .gemini_thinking =
                choice.map(|budget| format!("budget {budget} (support unconfirmed)"));
            let text = render(&snapshot);
            assert!(text.contains(expected), "{text}");
            assert!(text.contains("Loaded config thinking budget 0"), "{text}");
            assert!(text.contains("Account profile anonymous"), "{text}");
            assert!(
                !text.contains("Account profile profile: anonymous"),
                "{text}"
            );
            assert_eq!(text.contains("Thinking selection"), differs, "{text}");
        }
    }

    #[test]
    fn terminal_write_approval_and_inspector_distinguish_del_from_plain_and_literal_text() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        let area = Rect::new(0, 0, 80, 24);
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        for (chars, shown) in [
            ("abc", "abc"),
            ("ab\u{7f}c", r"ab\u007fc"),
            (r"ab\u007fc", r"ab\\u007fc"),
            ("a\u{9b}\u{202e}\n", r"a\u009b\u202e\n"),
        ] {
            let mut write = tool(None);
            write.operation = crate::tools::PROCESS_TASK_WRITE_OPERATION.to_owned();
            write.arguments = serde_json::json!({
                "schema_version": 1, "task_id": "term", "chars": chars
            })
            .to_string();
            write.resources = vec!["process_task:term:stdin".to_owned()];
            write.effects[0].recovery = EffectRecoveryView::ManualRecovery;
            write.state = ToolViewState::ApprovalPending;
            let view = std::sync::Arc::make_mut(&mut snapshot.view);
            view.runtime.turn = Some(crate::interface::TurnSnapshot {
                turn_id: write.turn_id.clone(),
                state: SnapshotTurnState::Active,
                pending_approvals: vec![ApprovalSnapshot {
                    approval_id: codepursuit_protocol::ApprovalId::new("terminal-write").unwrap(),
                    tool_call_id: write.tool_call_id.clone(),
                    intent_digest: write.intent_digest.clone(),
                }],
                pending_interaction: None,
            });
            view.items = vec![ProductViewItem {
                ledger_index: 0,
                updated_at: 0,
                content: ProductViewContent::Tool(Box::new(write)),
            }];
            let action = project_action(&snapshot).unwrap();
            for inspect in [false, true] {
                terminal
                    .draw(|frame| {
                        if inspect {
                            render_inspector(frame, area, &snapshot, InspectorTarget::Tool(0));
                        } else {
                            render_action(frame, area, &action, 0, &snapshot);
                        }
                    })
                    .unwrap();
                let screen = terminal
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>();
                assert!(
                    screen.contains(&format!(r#""chars": "{shown}""#)),
                    "inspect={inspect} input={chars:?} {screen}"
                );
            }
        }
    }

    #[test]
    fn remote_mcp_approval_names_external_service_effect_at_narrow_width() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        let turn_id = TurnId::new("remote-mcp-turn").unwrap();
        let approval_id = codepursuit_protocol::ApprovalId::new("remote-mcp-approval").unwrap();
        let mut remote_tool = tool(None);
        remote_tool.turn_id = turn_id.clone();
        remote_tool.principal_kind = ToolPrincipalKindView::Mcp;
        remote_tool.principal_id = "weather".to_owned();
        remote_tool.operation = "mcp.tools/call".to_owned();
        remote_tool.resources = vec![
            "mcp:weather:https://mcp.example.net/mcp".to_owned(),
            "mcp-header-map-sha256:deadbeef".to_owned(),
        ];
        remote_tool.egress_destinations = vec!["https://mcp.example.net/mcp".to_owned()];
        remote_tool.state = ToolViewState::ApprovalPending;
        let tool_call_id = remote_tool.tool_call_id.clone();
        let intent_digest = remote_tool.intent_digest.clone();
        {
            let view = std::sync::Arc::make_mut(&mut snapshot.view);
            view.items.push(ProductViewItem {
                ledger_index: 0,
                updated_at: 0,
                content: ProductViewContent::Tool(Box::new(remote_tool)),
            });
            view.runtime.turn = Some(crate::interface::TurnSnapshot {
                turn_id,
                state: SnapshotTurnState::Active,
                pending_approvals: vec![ApprovalSnapshot {
                    approval_id,
                    tool_call_id,
                    intent_digest,
                }],
                pending_interaction: None,
            });
        }

        let mut terminal = Terminal::new(TestBackend::new(45, 24)).unwrap();
        let mut renderer = super::super::Renderer::default();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("remote MCP call"), "{rendered}");
        assert!(rendered.contains("external service state"), "{rendered}");
    }

    #[test]
    fn research_approval_keeps_all_mcp_sources_readable_when_wrapped() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        let turn_id = TurnId::new("research-mcp-approval-turn").unwrap();
        let approval_id = codepursuit_protocol::ApprovalId::new("research-mcp-approval").unwrap();
        let endpoints = (0..6)
            .map(|index| {
                format!(
                    "https://server-{index}.example.test/{}/mcp/version/{index}/view/full",
                    "a".repeat(120)
                )
            })
            .collect::<Vec<_>>();
        let sources = endpoints
            .iter()
            .enumerate()
            .map(|(index, endpoint)| {
                let server = format!("server-{index}");
                let native_tool = format!("search_{index}");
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
        let mut research_tool = tool(None);
        research_tool.turn_id = turn_id.clone();
        research_tool.principal_kind = ToolPrincipalKindView::RuntimeSubagent;
        research_tool.principal_id = "research".to_owned();
        research_tool.operation = crate::research::RESEARCH_OPERATION.to_owned();
        research_tool.arguments = serde_json::json!({
            "task": "Inspect sources",
            "web_urls": ["https://docs.example.test/guide"],
            "mcp_search_sources": sources,
        })
        .to_string();
        research_tool.state = ToolViewState::ApprovalPending;
        let tool_call_id = research_tool.tool_call_id.clone();
        let intent_digest = research_tool.intent_digest.clone();
        {
            let view = std::sync::Arc::make_mut(&mut snapshot.view);
            view.items.push(ProductViewItem {
                ledger_index: 0,
                updated_at: 0,
                content: ProductViewContent::Tool(Box::new(research_tool)),
            });
            view.runtime.turn = Some(crate::interface::TurnSnapshot {
                turn_id,
                state: SnapshotTurnState::Active,
                pending_approvals: vec![ApprovalSnapshot {
                    approval_id,
                    tool_call_id,
                    intent_digest,
                }],
                pending_interaction: None,
            });
        }

        let action = project_action(&snapshot).unwrap();
        let scope = action.lines.iter().map(Line::to_string).collect::<Vec<_>>();
        let scope_text = scope.join("\n");
        for expected in [
            "any values for all of its existing parameters",
            "queries and other parameters",
            "multiple times",
            "separately selected web URLs",
            "no Workspace editing or commands",
        ] {
            assert!(scope_text.contains(expected), "{scope_text}");
        }
        let source_lines = action
            .lines
            .iter()
            .filter(|line| line.to_string().starts_with("  MCP search "))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(source_lines.len(), endpoints.len());
        for (index, (line, endpoint)) in source_lines.iter().zip(&endpoints).enumerate() {
            let text = line.to_string();
            for expected in [
                format!("server: server-{index}"),
                format!("native tool: search_{index}"),
                "authentication: anonymous".to_owned(),
                format!("endpoint: {endpoint}"),
            ] {
                assert!(text.contains(&expected), "{text}");
            }
        }

        let sources_action = ActionCard {
            lines: source_lines,
            ..action
        };
        let area = Rect::new(0, 0, 45, 12);
        let limit = action_scroll_limit(&sources_action, area);
        assert!(limit > 0);
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let mut seen = vec![false; endpoints.len()];
        for scroll in 0..=limit {
            terminal
                .draw(|frame| render_action(frame, area, &sources_action, scroll, &snapshot))
                .unwrap();
            let visible = terminal
                .backend()
                .buffer()
                .content()
                .chunks(usize::from(area.width))
                .skip(1)
                .take(usize::from(area.height - 3))
                .flat_map(|row| {
                    row.iter()
                        .skip(1)
                        .take(usize::from(area.width - 2))
                        .map(|cell| cell.symbol())
                })
                .collect::<String>();
            let compact = visible
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect::<String>();
            for (found, endpoint) in seen.iter_mut().zip(&endpoints) {
                *found |= compact.contains(endpoint);
            }
        }
        assert!(seen.iter().all(|found| *found), "{seen:?}");
    }

    #[test]
    fn response_capacity_rejection_is_visible_in_action_and_inspector() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        {
            let view = std::sync::Arc::make_mut(&mut snapshot.view);
            view.runtime.turn = Some(crate::interface::TurnSnapshot {
                turn_id: TurnId::new("capacity-turn").unwrap(),
                state: SnapshotTurnState::Failed,
                pending_approvals: Vec::new(),
                pending_interaction: None,
            });
            view.current_attempt = Some(AttemptView {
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
                usage: vec![ProviderUsageView {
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
            view.last_context = None;
        }

        for state in [SnapshotTurnState::Failed, SnapshotTurnState::Interrupted] {
            std::sync::Arc::make_mut(&mut snapshot.view)
                .runtime
                .turn
                .as_mut()
                .unwrap()
                .state = state;
            let action = project_action(&snapshot).unwrap();
            assert!(matches!(action.kind, ActionKind::Problem));
            assert_eq!(action.title, "Response not accepted · Ctrl+O inspect");
            let text = action
                .lines
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("Provider completed"), "{text}");
            assert!(text.contains("262699 bytes (limit 262144 bytes"), "{text}");
            assert!(
                text.contains("public response text plus native carrier"),
                "{text}"
            );
            assert!(text.contains("not executed"), "{text}");
        }

        let mut terminal = Terminal::new(TestBackend::new(120, 28)).unwrap();
        let mut renderer = super::super::Renderer::default();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("Provider completed"), "{rendered}");
        assert!(rendered.contains("262699 bytes"), "{rendered}");
        assert!(rendered.contains("262144 bytes"), "{rendered}");

        let inspector = session_inspector_lines(&snapshot)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(inspector.contains("Provider completed"), "{inspector}");
        assert!(
            inspector.contains("262699 bytes (limit 262144 bytes"),
            "{inspector}"
        );
        assert!(inspector.contains("Total tokens"), "{inspector}");
        assert!(inspector.contains("30020"), "{inspector}");
    }

    #[test]
    fn not_sent_is_visible_in_action_and_inspector_with_failed_turn() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        {
            let view = std::sync::Arc::make_mut(&mut snapshot.view);
            view.runtime.turn = Some(crate::interface::TurnSnapshot {
                turn_id: TurnId::new("not-sent-turn").unwrap(),
                state: SnapshotTurnState::Failed,
                pending_approvals: Vec::new(),
                pending_interaction: None,
            });
            view.current_attempt = Some(AttemptView {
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
        }
        let action = project_action(&snapshot).unwrap();
        assert_eq!(action.title, "Not sent · Ctrl+O inspect");
        let action_text = action
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            action_text.contains("Not sent: budget exhausted (reason truncated)"),
            "{action_text}"
        );
        assert!(action_text.contains("send a new message"), "{action_text}");
        let inspector = session_inspector_lines(&snapshot)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            inspector.contains("Not sent: budget exhausted (reason truncated)"),
            "{inspector}"
        );
        assert_eq!(super::super::phase(&snapshot).0, "Failed");
        let mut terminal = Terminal::new(TestBackend::new(120, 28)).unwrap();
        let mut renderer = super::super::Renderer::default();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("Not sent"), "{rendered}");
        assert!(rendered.contains("budget exhausted"), "{rendered}");
        assert!(rendered.contains("reason truncated"), "{rendered}");

        snapshot.problem = Some(crate::interface::InterfaceProblem {
            code: "session.provider_not_started".to_owned(),
            message: "compaction request was not sent: separate cause".to_owned(),
            cause_class: InterfaceCauseClass::MalformedInput,
            remediation: "correct the compaction request".to_owned(),
        });
        let action = project_action(&snapshot).unwrap();
        let problem_text = action
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            problem_text.contains("compaction request was not sent: separate cause"),
            "{problem_text}"
        );
        assert!(
            problem_text.contains("Not sent: budget exhausted (reason truncated)"),
            "{problem_text}"
        );
    }

    #[test]
    fn failed_provider_cause_is_visible_in_action_card_and_session_inspector() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        {
            let view = std::sync::Arc::make_mut(&mut snapshot.view);
            view.runtime.turn = Some(crate::interface::TurnSnapshot {
                turn_id: TurnId::new("failed-turn").unwrap(),
                state: SnapshotTurnState::Failed,
                pending_approvals: Vec::new(),
                pending_interaction: None,
            });
            view.current_attempt = Some(AttemptView {
                actual_service_tier: None,
                actual_speed: None,
                attempt_id: ModelAttemptId::new("failed-attempt").unwrap(),
                outcome: Some(ModelAttemptOutcomeView::Failed),
                terminal_cause: Some(ProviderTerminalCauseView::Failure {
                    class: ProviderFailureClassView::Authentication,
                    code: "invalid_api_key".to_owned(),
                    message: "credential rejected\u{001b}[31m".to_owned(),
                }),
                retry_at_unix_ms: None,
                retry_not_before_unix_ms: None,
                dispatch_not_started: None,
                response_rejection: None,
                usage: Vec::new(),
                diagnostics: Vec::new(),
            });
        }

        let action = project_action(&snapshot).expect("failed request has an action card");
        assert!(matches!(action.kind, ActionKind::Problem));
        assert_eq!(action.title, "Request failed · Ctrl+O inspect");
        let action_text = action
            .lines
            .iter()
            .map(Line::to_string)
            .chain(std::iter::once(action.prompt.clone()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            action_text
                .contains("authentication invalid_api_key: credential rejected\\u{001B}[31m")
        );
        assert!(action_text.contains("Check the configured API credential"));
        assert!(action_text.contains("Edit message"));
        assert!(action_text.contains("↑ recall"));
        assert!(action_text.contains("Ctrl+O inspect"));

        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        let mut renderer = super::super::Renderer::default();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(
            rendered.contains("authentication invalid_api_key"),
            "{rendered}"
        );
        assert!(
            rendered.contains("credential rejected\\u{001B}[31m"),
            "{rendered}"
        );

        let mut narrow = Terminal::new(TestBackend::new(44, 20)).unwrap();
        narrow
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let narrow_text = narrow
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(narrow_text.contains("Ctrl+O inspect"), "{narrow_text}");
        assert!(narrow_text.contains("authentication"), "{narrow_text}");

        snapshot.inspector = Some(InspectorTarget::Session);
        let inspector_text = session_inspector_lines(&snapshot)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            inspector_text
                .contains("authentication invalid_api_key: credential rejected\\u{001B}[31m")
        );
        assert!(inspector_text.contains("Check the configured API credential"));
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let inspected = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(inspected.contains("Current attempt"), "{inspected}");
        assert!(
            inspected.contains("authentication invalid_api_key"),
            "{inspected}"
        );

        {
            let view = std::sync::Arc::make_mut(&mut snapshot.view);
            view.current_attempt.as_mut().unwrap().terminal_cause =
                Some(ProviderTerminalCauseView::Failure {
                    class: ProviderFailureClassView::RateLimit,
                    code: "rate_limit".to_owned(),
                    message: "try again later".to_owned(),
                });
        }
        let rate_limit = project_action(&snapshot).expect("rate limit has an action card");
        let rate_limit_text = rate_limit
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let rate_limit_cause = snapshot
            .view
            .current_attempt
            .as_ref()
            .unwrap()
            .terminal_cause
            .as_ref()
            .unwrap();
        assert_eq!(rate_limit_cause.summary(), "rate_limit: try again later");
        assert!(rate_limit_text.contains("rate_limit: try again later"));
        assert!(!rate_limit_text.contains("rate_limit rate_limit: try again later"));
        assert!(rate_limit_text.contains("Wait for the Provider limit to reset"));

        std::sync::Arc::make_mut(&mut snapshot.view)
            .runtime
            .turn
            .as_mut()
            .unwrap()
            .state = SnapshotTurnState::RecoveryRequired;
        assert!(matches!(
            project_action(&snapshot).unwrap().kind,
            ActionKind::Recovery
        ));
        std::sync::Arc::make_mut(&mut snapshot.view)
            .runtime
            .turn
            .as_mut()
            .unwrap()
            .state = SnapshotTurnState::Failed;
        snapshot.problem = Some(crate::interface::InterfaceProblem {
            code: "local.problem".to_owned(),
            message: "local issue".to_owned(),
            cause_class: InterfaceCauseClass::MalformedInput,
            remediation: "fix the local issue".to_owned(),
        });
        assert_eq!(project_action(&snapshot).unwrap().title, "local.problem");
    }

    #[test]
    fn session_inspector_keeps_permission_review_details_reachable() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        std::sync::Arc::make_mut(&mut snapshot.view).permission_review =
            Some(crate::PermissionReviewView {
                status: crate::PermissionReviewStatusView::Allowed,
                intent_digest: "digest".to_owned(),
                operation: "process.run".to_owned(),
                reason: Some("bounded reviewer accepted the command".to_owned()),
                usage: vec![crate::ProviderUsageView {
                    source: crate::UsageSourceView::ProviderReported,
                    finality: crate::UsageFinalityView::Final,
                    input_tokens: Some(31),
                    output_tokens: Some(7),
                    cache_creation_input_tokens: None,
                    cached_input_tokens: None,
                    reasoning_tokens: None,
                    total_tokens: Some(38),
                }],
            });

        let text = session_inspector_lines(&snapshot)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Automatic permission review"), "{text}");
        assert!(text.contains("allowed"), "{text}");
        assert!(text.contains("process.run"), "{text}");
        assert!(text.contains("bounded reviewer accepted"), "{text}");
        assert!(text.contains("provider-reported"), "{text}");
        assert!(text.contains("input 31"), "{text}");
    }

    #[test]
    fn rejected_arguments_are_visible_without_parsing_or_invented_effect_metadata() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        std::sync::Arc::make_mut(&mut snapshot.view)
            .items
            .push(ProductViewItem {
                ledger_index: 0,
                updated_at: 0,
                content: ProductViewContent::ToolRejected {
                    turn_id: TurnId::new("rejected-turn").unwrap(),
                    attempt_id: ModelAttemptId::new("rejected-attempt").unwrap(),
                    tool_call_id: ToolCallId::new("rejected-call").unwrap(),
                    operation: "workspace.read".to_owned(),
                    arguments: "{invalid JSON".to_owned(),
                    message: "expected a quoted field name".to_owned(),
                },
            });
        let (_, lines) = inspector_content(&snapshot, InspectorTarget::Tool(0));
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("{invalid JSON"));
        assert!(text.contains("expected a quoted field name"));
        assert!(text.contains("not executed"));
        assert!(!text.contains("Intent"));
        assert!(!text.contains("Effects"));
    }

    #[test]
    fn inspector_withholds_sensitive_results() {
        let sensitive = ToolResult::text(
            "never-show-this",
            ToolResultSensitivity::Sensitive,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .expect("valid Tool result");
        let lines = tool_inspector_lines(&tool(Some(sensitive)), None, &[]);
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("never-show-this"));
        assert!(text.contains("sensitive content withheld"));
    }

    #[test]
    fn inspector_separates_raw_image_bytes_from_text_context_bytes() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        std::sync::Arc::make_mut(&mut snapshot.view).last_context =
            Some(crate::ContextWindowView {
                attempt_id: ModelAttemptId::new("image-attempt").unwrap(),
                kind: crate::ContextDispatchKindView::Turn,
                active: false,
                compiled_bytes: 123,
                image_bytes: 456,
                budget_bytes: 789,
                budget_assessment: None,
                usage: Vec::new(),
            });
        let text = session_inspector_lines(&snapshot)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.lines()
                .any(|line| line.contains("Compiled bytes") && line.ends_with("123")),
            "{text}"
        );
        assert!(
            text.lines()
                .any(|line| line.contains("Raw image bytes") && line.ends_with("456")),
            "{text}"
        );
    }

    #[test]
    fn inspector_renders_captured_process_streams_as_lines_before_request_metadata() {
        let result = ToolResult::json(
            r#"{"termination":"exited","exit_code":0,"stdout":"first output line\nsecond output line\n","stderr":"warning: example\n","stdout_omitted_bytes":0,"stderr_omitted_bytes":0}"#,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        ).unwrap();
        let mut tool = tool(Some(result));
        tool.operation = crate::PROCESS_RUN_OPERATION.to_owned();
        tool.arguments = r#"{"argv":["cargo","test"],"cwd":null,"timeout_ms":2000}"#.to_owned();
        let rows = tool_inspector_lines(&tool, None, &[])
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();
        assert!(
            rows.iter().any(|row| row == "  │ first output line"),
            "{rows:?}"
        );
        assert!(
            rows.iter().any(|row| row == "  │ second output line"),
            "{rows:?}"
        );
        assert!(
            rows.iter()
                .position(|row| row.contains("first output line"))
                .unwrap()
                < rows.iter().position(|row| row.contains("Request")).unwrap()
        );
    }

    #[test]
    fn inspector_renders_background_task_metadata_and_bounded_page() {
        let task = BackgroundTaskView {
            launch: None,
            task_id: "task-inspector".to_owned(),
            state: "exited".to_owned(),
            ready: true,
            kind: "process".to_owned(),
            program: "/bin/sh -c 'printf watcher output'".to_owned(),
            cwd: Some("src".to_owned()),
            timeout_ms: 120_000,
            terminal_json: Some(
                r#"{"state":"exited","exit_code":7,"stdout_retained_bytes":5,"stdout_omitted_bytes":3,"stderr_retained_bytes":0,"stderr_omitted_bytes":0}"#
                    .to_owned(),
            ),
            objective: None,
            child_session_id: None,
            model: None,
            effort: None,
        };
        let page = crate::tui::BackgroundTaskOutputPageView {
            task_id: task.task_id.clone(),
            stream: codepursuit_protocol::ToolOutputStream::Stdout,
            combined_terminal: true,
            page: ToolOutputPage {
                bytes: b"hello".to_vec(),
                offset: 0,
                stored_bytes: 5,
                head_bytes: 5,
                unavailable_bytes: 3,
                next_offset: None,
            },
        };
        let rows = background_task_inspector_lines(&task, Some(&page));
        let text = rows
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("task-inspector"), "{text}");
        assert!(text.contains("watcher output"), "{text}");
        assert!(text.contains("Exit"), "{text}");
        assert!(text.contains("7"), "{text}");
        assert!(text.contains("combined terminal stream"), "{text}");
        assert!(text.contains("merged into stdout"), "{text}");
        assert!(text.contains("Bounded output"), "{text}");
        assert!(text.contains("stdout · bytes 0..5 of 8 total"), "{text}");
        assert!(text.contains("bytes 5..8 unavailable"), "{text}");
        assert!(text.contains("hello"), "{text}");
    }

    #[test]
    fn inspector_scroll_limit_keeps_a_wrapped_background_output_marker_visible() {
        let task = BackgroundTaskView {
            launch: None,
            task_id: "task-latest-output".to_owned(),
            state: "running".to_owned(),
            ready: true,
            kind: "process".to_owned(),
            program: "server".to_owned(),
            cwd: None,
            timeout_ms: 0,
            terminal_json: None,
            objective: None,
            child_session_id: None,
            model: None,
            effort: None,
        };
        let mut bytes = vec![b'x'; 800];
        bytes.extend_from_slice(b"latest-output-marker");
        let total_bytes = u64::try_from(bytes.len()).unwrap();
        let page = crate::tui::BackgroundTaskOutputPageView {
            task_id: task.task_id.clone(),
            stream: codepursuit_protocol::ToolOutputStream::Stdout,
            combined_terminal: false,
            page: ToolOutputPage {
                stored_bytes: total_bytes,
                head_bytes: total_bytes,
                bytes,
                offset: 0,
                unavailable_bytes: 0,
                next_offset: Some(total_bytes),
            },
        };
        let lines = background_task_inspector_lines(&task, Some(&page));
        let area = ratatui::layout::Rect::new(0, 0, 48, 9);
        let scroll = inspector_scroll_limit(&lines, area);
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    Paragraph::new(Text::from(lines.clone()))
                        .block(
                            Block::default()
                                .title(" Background task ")
                                .borders(Borders::ALL),
                        )
                        .wrap(Wrap { trim: false })
                        .scroll((scroll, 0)),
                    area,
                );
            })
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("latest-output-marker"), "{rendered}");
    }

    #[test]
    fn inspector_explains_zero_background_timeout_as_no_automatic_deadline() {
        let task = BackgroundTaskView {
            launch: None,
            task_id: "task-no-deadline-inspector".to_owned(),
            state: "running".to_owned(),
            ready: true,
            kind: "process".to_owned(),
            program: "/bin/sleep 30".to_owned(),
            cwd: None,
            timeout_ms: 0,
            terminal_json: None,
            objective: None,
            child_session_id: None,
            model: None,
            effort: None,
        };
        let text = background_task_inspector_lines(&task, None)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("no automatic deadline"), "{text}");
        assert!(!text.contains("0 ms"), "{text}");
    }

    #[test]
    fn inspector_renders_research_task_evidence_without_process_output_controls() {
        let task = BackgroundTaskView {
            launch: None,
            task_id: "research-task-inspector".to_owned(),
            state: "completed".to_owned(),
            ready: true,
            kind: "research".to_owned(),
            program: "read-only research".to_owned(),
            cwd: None,
            timeout_ms: 120_000,
            terminal_json: Some(
                r#"{"state":"completed","summary":"Found the loader in src/config.rs","model_requests":4,"tool_calls":3,"usage":[{"source":"provider_reported","finality":"final","input_tokens":1700,"output_tokens":300,"cached_input_tokens":500,"reasoning_tokens":100,"total_tokens":2000}]}"#.to_owned(),
            ),
            objective: Some("Trace configuration loading".to_owned()),
            child_session_id: Some("research-child".to_owned()),
            model: Some("fixture-model".to_owned()),
            effort: Some("high".to_owned()),
        };
        let rows = background_task_inspector_lines(&task, None);
        let text = rows
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Background research"), "{text}");
        assert!(text.contains("Trace configuration loading"), "{text}");
        assert!(text.contains("research-child"), "{text}");
        assert!(text.contains("Found the loader in src/config.rs"), "{text}");
        assert!(text.contains("Model requests"), "{text}");
        assert!(text.contains("Observed usage"), "{text}");
        assert!(text.contains("observations=1/4 (1 final)"), "{text}");
        assert!(text.contains("input 1700"), "{text}");
        assert!(text.contains("output 300"), "{text}");
        assert!(text.contains("total 2000"), "{text}");
        assert!(!text.contains("input_tokens"), "{text}");
        assert!(!text.contains("cached_input_tokens"), "{text}");
        assert!(!text.contains("\"usage\":["), "{text}");
        assert!(!text.contains("stdout"), "{text}");
        assert!(!text.contains("o output"), "{text}");
    }

    #[test]
    fn inspector_renders_background_launch_without_exit_or_stream_assumptions() {
        let result = ToolResult::json(
            r#"{"schema_version":1,"operation":"process.run","task_id":"task-detail-render","state":"failed","ready":false,"termination":"not_started","exit_code":null,"sandbox":"strong","filesystem":"workspace_read_write","network":"denied","error":"start_failed","detail":"background process did not start: cwd is missing"}"#,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        let mut background = tool(Some(result));
        background.operation = crate::PROCESS_RUN_OPERATION.to_owned();
        background.arguments =
            r#"{"argv":["/bin/sh","watcher.sh"],"background":true,"timeout_ms":30000}"#.to_owned();
        let rows = tool_inspector_lines(&background, None, &[])
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();
        let text = rows.join("\n");
        assert!(text.contains("Task"), "{text}");
        assert!(text.contains("task-detail-render"), "{text}");
        assert!(text.contains("State"), "{text}");
        assert!(text.contains("failed"), "{text}");
        assert!(text.contains("Error"), "{text}");
        assert!(text.contains("start_failed"), "{text}");
        assert!(!text.contains("Timeout"), "{text}");
        assert!(!text.contains("stdout"), "{text}");
        assert!(!text.contains("exit_code"), "{text}");
    }

    #[test]
    fn inspector_shows_background_verification_launch_state_and_refusal() {
        use serde_json::json;
        for (state, outcome, payload) in [
            (
                ToolViewState::Succeeded,
                EffectOutcome::Applied,
                json!({"task_id":"task-gate","state":"running","ready":true,"timeout_ms":30000}),
            ),
            (
                ToolViewState::Failed,
                EffectOutcome::Failed,
                json!({"state":"failed","ready":false,"error":"goal_terminal",
                    "detail":"a completed or blocked Session Goal Turn cannot start new background work"}),
            ),
            (
                ToolViewState::OutcomeUnknown,
                EffectOutcome::OutcomeUnknown,
                json!({"state":"outcome_unknown"}),
            ),
        ] {
            let result = ToolResult::json(
                payload.to_string(),
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::ToolOutput,
            )
            .unwrap();
            let mut launch = tool(Some(result));
            launch.operation = crate::VERIFICATION_RUN_OPERATION.to_owned();
            launch.arguments = r#"{"argv":["cargo","test"],"background":true}"#.to_owned();
            launch.state = state;
            let Some(CanonicalToolOutcome::Effect(effect)) = &mut launch.outcome else {
                unreachable!()
            };
            effect.outcome = outcome;
            let rows: Vec<_> = tool_inspector_lines(&launch, None, &[])
                .iter()
                .map(Line::to_string)
                .collect();
            let field = |label: &str| {
                rows.iter().find_map(|line| {
                    line.trim_start()
                        .strip_prefix(label)
                        .and_then(|suffix| suffix.strip_prefix(' '))
                        .map(str::trim)
                })
            };
            assert_eq!(
                field("Launch state"),
                Some(match state {
                    ToolViewState::Succeeded => "accepted",
                    ToolViewState::Failed => "failed",
                    ToolViewState::OutcomeUnknown => "outcome unknown",
                    _ => unreachable!(),
                })
            );
            assert_eq!(field("State at launch"), payload["state"].as_str());
            assert_eq!(field("Task"), payload["task_id"].as_str());
            assert_eq!(field("Error"), payload["error"].as_str());
            assert_eq!(field("Detail"), payload["detail"].as_str());
            assert!(
                rows.iter()
                    .all(|line| !line.contains("passed") && !line.contains("stdout")),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn inspector_renders_unavailable_output_page_without_expecting_bytes() {
        let result = ToolResult::json(
            r#"{"schema_version":1,"operation":"process.output.read","attempt_id":"attempt","effect_id":"effect","stream":"stdout","offset":4096,"error":"output_unavailable","detail":"retained output was not saved"}"#,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        let mut tool = tool(Some(result));
        tool.operation = crate::PROCESS_OUTPUT_READ_OPERATION.to_owned();
        tool.arguments = r#"{"attempt_id":"attempt","effect_id":"effect","stream":"stdout","offset":4096,"max_bytes":4096}"#.to_owned();
        let rows = tool_inspector_lines(&tool, None, &[])
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();
        let text = rows.join("\n");
        assert!(text.contains("output_unavailable"), "{text}");
        assert!(text.contains("retained output was not saved"), "{text}");
        assert!(!text.contains("Page bytes"), "{text}");
    }

    #[test]
    fn inspector_marks_the_raw_head_tail_gap_at_its_byte_boundary() {
        let result = ToolResult::json(
            r#"{"stdout_capture_end":"drain_deadline","stderr_capture_end":"eof"}"#,
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        let mut tool = tool(Some(result));
        tool.operation = crate::PROCESS_RUN_OPERATION.to_owned();
        let page = crate::tui::ToolOutputPageView {
            attempt_id: tool.attempt_id.clone(),
            tool_call_id: tool.tool_call_id.clone(),
            stream: codepursuit_protocol::ToolOutputStream::Stdout,
            page: ToolOutputPage {
                bytes: b"head\n\x1b[31mtail\n".to_vec(),
                offset: 2,
                stored_bytes: 17,
                head_bytes: 7,
                unavailable_bytes: 128,
                next_offset: None,
            },
        };
        let rows = tool_inspector_lines_with_output(&tool, None, &[], Some(&page))
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>();
        let text = rows.join("\n");
        let capture_gap = text
            .find("stdout: output incomplete (capture ended: drain_deadline)")
            .expect("the final retained page preserves the original capture gap");
        assert!(capture_gap < text.find("Page bytes").unwrap(), "{text}");
        assert!(text.contains("Range"), "{text}");
        assert!(text.contains("stdout · bytes 2.."), "{text}");
        assert!(text.contains("Missing"), "{text}");
        assert!(
            text.contains("128 bytes unavailable at retained byte 7"),
            "{text}"
        );
        assert!(text.contains("\\u{001B}[31m"), "{text}");
        assert!(!text.contains("Principal"), "{text}");
        assert!(!text.contains("Intent"), "{text}");
        assert!(!text.contains("Outcome"), "{text}");
        assert!(!text.contains("Request"), "{text}");
    }

    #[test]
    fn retained_output_inspector_keeps_the_denial_note_visible_and_safe() {
        let mut tool = tool(None);
        tool.approval = Some(crate::view::ApprovalView {
            approval_id: codepursuit_protocol::ApprovalId::new("approval-note-detail").unwrap(),
            decision: Some(codepursuit_protocol::ApprovalDecision::Deny),
            rejection_note: Some("change this exact path\u{001b}[2J".to_owned()),
            permission_rule_id: None,
        });
        let page = crate::tui::ToolOutputPageView {
            attempt_id: tool.attempt_id.clone(),
            tool_call_id: tool.tool_call_id.clone(),
            stream: codepursuit_protocol::ToolOutputStream::Stdout,
            page: ToolOutputPage {
                bytes: b"out".to_vec(),
                offset: 0,
                stored_bytes: 3,
                head_bytes: 3,
                unavailable_bytes: 0,
                next_offset: None,
            },
        };
        let text = tool_inspector_lines_with_output(&tool, None, &[], Some(&page))
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let page_body = text.find("Page bytes").unwrap();
        let note_heading = text.find("Rejection note").unwrap();
        assert!(page_body < note_heading, "{text}");
        assert!(text.find("  │ out").unwrap() < note_heading, "{text}");
        assert!(text.contains("Rejection note"), "{text}");
        assert!(
            text.contains("change this exact path\\u{001B}[2J"),
            "{text}"
        );
        assert!(!text.contains('\u{001b}'));
    }

    fn tool(result: Option<ToolResult>) -> ToolView {
        ToolView {
            turn_id: TurnId::new("turn".to_owned()).unwrap(),
            attempt_id: ModelAttemptId::new("attempt".to_owned()).unwrap(),
            tool_call_id: ToolCallId::new("tool".to_owned()).unwrap(),
            intent_digest: "sha256:intent".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: "workspace.read".to_owned(),
            arguments: r#"{"path":"README.md"}"#.to_owned(),
            resources: vec!["workspace:detail-render-workspace:README.md:read".to_owned()],
            egress_destinations: Vec::new(),
            effects: vec![ToolEffectView {
                effect_id: EffectId::new("effect".to_owned()).unwrap(),
                recovery: EffectRecoveryView::SafeRetry,
            }],
            approval: None,
            state: ToolViewState::Succeeded,
            outcome: result.map(|result| {
                CanonicalToolOutcome::Effect(EffectToolOutcome {
                    effect_id: EffectId::new("effect".to_owned()).unwrap(),
                    outcome: EffectOutcome::Applied,
                    result: Some(result),
                })
            }),
        }
    }
}
