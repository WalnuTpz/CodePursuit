mod changes;
mod detail;
mod search;
pub(super) use search::Reader;
pub(crate) use search::search_lines;
mod transcript;

use crate::coding_child::CodingChildPrompt;
use crate::interface::{InterfaceProblem, SnapshotTurnState};
use crate::owner::ProcessLiveOutput;
use crate::terminal_text::terminal_text;
use crate::{InvocationDisclosure, ProductView, ToolView};
use codepursuit_core::InputAttachmentSelection;
use codepursuit_protocol::{ProviderLiveSignal, TurnFailureReason};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::changes::ChangesSnapshot;
use super::composer::InputRows;
use super::input_recovery::{RecoveryPanel, state_label};
use super::inspection::ManagedDetail;
use super::selection;
use super::style;
use super::{DecisionFrame, InspectorTarget, chinese_ui, ui_text};
pub(super) use changes::{
    changes_patch_area, initial_patch_scroll, patch_page_step, patch_scroll_limit,
    reflow_patch_scroll,
};
use changes::{render_changes, render_verifications};
use detail::{ActionKind, action_height, project_action, render_action, render_inspector};

const MAX_COMPOSER_HEIGHT: u16 = 10;
const MAX_MENU_ITEMS: usize = 6;
const FOOTER_FIELD_GAP: &str = "    ";
const MAX_CONVERSATION_WIDTH: u16 = 120;

pub(super) fn conversation_width(terminal_width: u16) -> u16 {
    terminal_width.min(MAX_CONVERSATION_WIDTH)
}

pub(super) fn conversation_area(terminal: Rect) -> Rect {
    let width = conversation_width(terminal.width);
    Rect::new(
        terminal.x + (terminal.width - width) / 2,
        terminal.y,
        width,
        terminal.height,
    )
}

pub(super) fn source_overlay_areas(terminal: Rect) -> [Rect; 2] {
    Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(terminal)
}

#[derive(Clone, Copy)]
pub(super) struct ChangesLayout {
    pub(super) header: Rect,
    pub(super) body: Rect,
    pub(super) footer: Rect,
    pub(super) verification: Option<Rect>,
}

pub(super) fn changes_layout(
    area: Rect,
    verifications: &[crate::RecordedVerification],
) -> ChangesLayout {
    let verification_height = if verifications.is_empty() {
        0
    } else {
        changes::verification_panel_height(verifications, area.width)
    };
    changes_layout_with_panel(area, verification_height)
}

pub(super) fn changes_browser_layout(
    area: Rect,
    verifications: &[crate::RecordedVerification],
    selected: bool,
) -> ChangesLayout {
    if selected && !verifications.is_empty() {
        changes_layout_with_panel(area, 3)
    } else {
        changes_layout(area, verifications)
    }
}

fn changes_layout_with_panel(area: Rect, verification_height: u16) -> ChangesLayout {
    let header_height = area.height.min(1);
    let footer_height = u16::from(area.height > header_height);
    let [header, content, footer] = Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Min(1),
        Constraint::Length(footer_height),
    ])
    .areas(area);
    if verification_height > 0 && content.height >= 14 {
        let verification_height = verification_height.min(content.height.saturating_sub(8));
        let [body, verification] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(verification_height)])
                .areas(content);
        ChangesLayout {
            header,
            body,
            footer,
            verification: Some(verification),
        }
    } else {
        ChangesLayout {
            header,
            body: content,
            footer,
            verification: None,
        }
    }
}

#[derive(Clone, Copy)]
struct SlashCommand {
    name: &'static str,
    description: &'static str,
    description_zh: &'static str,
}

#[derive(Default)]
pub(super) struct Interactions {
    pub(super) search: Option<search::Target>,
    pub(super) transcript: Option<Arc<selection::TranscriptSurface>>,
    pub(super) composer: Option<ComposerHit>,
    pub(super) expandables: Vec<ExpandableHit>,
    pub(super) completion: Option<CompletionHit>,
    pub(super) decision_visible: bool,
}

/// A transcript row that can be expanded. Its id is the durable ledger item,
/// so one hit/selection path serves activities, Context rows, and reviews.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ExpandableHit {
    pub(super) area: Rect,
    pub(super) id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CompletionHit {
    pub(super) area: Rect,
    pub(super) first: usize,
}

pub(super) struct ComposerHit {
    area: Rect,
    input: Arc<String>,
    scroll: usize,
    prefix_rows: usize,
}

impl ComposerHit {
    pub(super) fn text_visible(&self) -> bool {
        self.area.width > 2
            && self.scroll + usize::from(self.area.height) > self.prefix_rows
            && self.area.height > 0
    }

    pub(super) fn contains(&self, column: u16, row: u16) -> bool {
        self.area.contains((column, row).into())
    }

    pub(super) fn scroll_position(&self) -> usize {
        self.scroll
    }

    pub(super) fn position(&self, input: &Arc<String>, column: u16, row: u16) -> Option<usize> {
        if !Arc::ptr_eq(input, &self.input) || !self.area.contains((column, row).into()) {
            return None;
        }
        let row = (usize::from(row - self.area.y) + self.scroll).checked_sub(self.prefix_rows)?;
        let column = usize::from(column - self.area.x).saturating_sub(2);
        Some(InputRows::new(input, self.area.width.saturating_sub(2)).position(row, column))
    }
}

const COMMANDS: [SlashCommand; 43] = [
    SlashCommand {
        name: "/help",
        description: "show keyboard shortcuts · 帮助",
        description_zh: "查看帮助和快捷键",
    },
    SlashCommand {
        name: "/new",
        description: "start an independent task",
        description_zh: "新建独立会话",
    },
    SlashCommand {
        name: "/rename",
        description: "name this Session or clear its name",
        description_zh: "命名会话或清除名称",
    },
    SlashCommand {
        name: "/config",
        description: "preview configuration changes; keep or start a new Session",
        description_zh: "预览配置变化，保留当前会话或新建会话",
    },
    SlashCommand {
        name: "/resume",
        description: "find saved tasks; --all selects across projects",
        description_zh: "恢复会话，--all 跨项目查找",
    },
    SlashCommand {
        name: "/fork",
        description: "branch history; --from selects an old request; files stay shared",
        description_zh: "从历史分支，--from 选择旧请求，文件仍共享",
    },
    SlashCommand {
        name: "/skill",
        description: "run a named Skill with a task",
        description_zh: "按名称运行技能",
    },
    SlashCommand {
        name: "/coding-role",
        description: "select captured role instructions and new child model preferences",
        description_zh: "为新编程子任务选择角色指令和模型偏好",
    },
    SlashCommand {
        name: "/skills",
        description: "browse Personal and Workspace Skills",
        description_zh: "浏览个人和工作区技能",
    },
    SlashCommand {
        name: "/template",
        description: "prepare a Skill draft or use --preview to keep your draft",
        description_zh: "准备技能草稿，--preview 只预览并保留原稿",
    },
    SlashCommand {
        name: "/status",
        description: "inspect Session, context, and usage",
        description_zh: "查看会话、上下文和用量",
    },
    SlashCommand {
        name: "/model",
        description: "show or switch the conversation model",
        description_zh: "查看或切换对话模型",
    },
    SlashCommand {
        name: "/effort",
        description: "choose a connected native reasoning effort",
        description_zh: "选择模型支持的推理强度",
    },
    SlashCommand {
        name: "/thinking",
        description: "choose native thinking or inspect its status",
        description_zh: "设置模型的思考方式或查看状态",
    },
    SlashCommand {
        name: "/language",
        description: "choose reply language · 语言",
        description_zh: "选择模型回复语言，界面语言不变",
    },
    SlashCommand {
        name: "/permissions",
        description: "choose a mode or manage exact-call rules",
        description_zh: "选择权限模式或管理精确调用规则",
    },
    SlashCommand {
        name: "/plan",
        description: "switch modes, browse answers or draft an implementation",
        description_zh: "切换规划模式、浏览回答或起草实施请求",
    },
    SlashCommand {
        name: "/goal",
        description: "set and manage a Session Goal",
        description_zh: "管理会话目标",
    },
    SlashCommand {
        name: "/checkpoint",
        description: "save the current stable Session boundary",
        description_zh: "保存当前稳定状态的检查点",
    },
    SlashCommand {
        name: "/rewind",
        description: "preview or explicitly apply a managed rewind",
        description_zh: "预览或确认执行受管回退",
    },
    SlashCommand {
        name: "/review",
        description: "review changes, recheck fixes, or inspect branch review status",
        description_zh: "审查变更、复查修复或查看分支审查状态",
    },
    SlashCommand {
        name: "/search",
        description: "find saved messages and Tool results",
        description_zh: "搜索已保存的消息和工具结果",
    },
    SlashCommand {
        name: "/copy",
        description: "copy the latest complete agent response",
        description_zh: "复制最近一次完整回复",
    },
    SlashCommand {
        name: "/partial",
        description: "read or continue unfinished provider output",
        description_zh: "查看或续写未完成的模型输出",
    },
    SlashCommand {
        name: "/open",
        description: "preview a Workspace path, or open it with --external",
        description_zh: "预览工作区路径，--external 用外部程序打开",
    },
    SlashCommand {
        name: "/mcp",
        description: "inspect MCP servers and their available operations",
        description_zh: "查看 MCP 服务和可用操作",
    },
    SlashCommand {
        name: "/lsp",
        description: "inspect language servers and query capabilities",
        description_zh: "查看语言服务及查询能力",
    },
    SlashCommand {
        name: "/hooks",
        description: "inspect configured after-edit checks",
        description_zh: "查看编辑后自动执行的检查",
    },
    SlashCommand {
        name: "/inspect",
        description: "inspect tools · latest activity or session details",
        description_zh: "查看工具、最近活动或会话详情",
    },
    SlashCommand {
        name: "/compact",
        description: "summarize older context; optional focus follows",
        description_zh: "压缩早期上下文，可指定摘要重点",
    },
    SlashCommand {
        name: "/steer",
        description: "guide the active turn or save text in a paused queue",
        description_zh: "补充本轮指引或保存到暂停的队列",
    },
    SlashCommand {
        name: "/interrupt",
        description: "stop this turn and all supervised tasks in this session",
        description_zh: "停止本轮和本会话所有受监督的任务",
    },
    SlashCommand {
        name: "/tasks",
        description: "background logs · wait for a task or /tasks stop ID",
        description_zh: "查看后台日志或等待，/tasks stop ID 只停止指定任务",
    },
    SlashCommand {
        name: "/queue",
        description: "inspect, reorder, resume, or discard queued follow-ups",
        description_zh: "查看、排序、恢复或清除排队消息",
    },
    SlashCommand {
        name: "/retry",
        description: "retry an unconfirmed input reservation",
        description_zh: "重试尚未确认的输入预留",
    },
    SlashCommand {
        name: "/draft",
        description: "inspect and recover unsent inputs",
        description_zh: "查看和恢复未发送的草稿",
    },
    SlashCommand {
        name: "/material",
        description: "view and select local input materials",
        description_zh: "查看和选择本地输入材料",
    },
    SlashCommand {
        name: "/attach",
        description: "add or list attachments; suggestions follow Workspace .gitignore",
        description_zh: "添加或列出附件，候选遵循工作区 .gitignore",
    },
    SlashCommand {
        name: "/attach-lines",
        description: "preview and attach an inclusive text line range",
        description_zh: "预览并附加指定行，含首尾两行",
    },
    SlashCommand {
        name: "/image",
        description: "preview, crop, shrink, or reset a selected PNG image",
        description_zh: "预览、裁剪、缩小或重置选中的 PNG 图片",
    },
    SlashCommand {
        name: "/detach",
        description: "remove a draft attachment",
        description_zh: "移除草稿附件",
    },
    SlashCommand {
        name: "/exit",
        description: "save and quit (/quit) · interrupts active work",
        description_zh: "保存草稿并退出（/quit），中断正在进行的工作",
    },
    SlashCommand {
        name: "/changes",
        description: "browse current Workspace changes and diffs",
        description_zh: "浏览当前工作区的变更与差异",
    },
];

// Keep each row in place across asynchronous changes. Esc still closes the
// popup when an approval arrives or a running turn has disabled a command.
#[derive(Clone, Copy, Default)]
pub(super) struct CommandMode {
    pub(super) active: bool,
    pub(super) approval: bool,
    pub(super) anthropic: bool,
    pub(super) plan: bool,
    pub(super) retry: bool,
    pub(super) attached: bool,
    pub(super) background: bool,
}

impl CommandMode {
    fn disabled(self, command: &str) -> Option<&'static str> {
        if self.approval
            && !matches!(
                command,
                "/tasks" | "/goal" | "/queue" | "/steer" | "/permissions"
            )
        {
            return Some(ui_text(
                "Unavailable · finish approval first (F2)",
                "暂不可用 · 请先按 F2 完成审批",
            ));
        }
        match command {
            "/new" | "/fork" | "/rewind" if self.background => Some(ui_text(
                "Unavailable · check running tasks with /tasks",
                "暂不可用 · 用 /tasks 查看运行中的任务",
            )),
            "/new" | "/fork" | "/model" | "/effort" | "/language" | "/checkpoint" | "/rewind"
            | "/review" | "/compact"
                if self.active =>
            {
                Some(ui_text(
                    "Unavailable · wait for the current work to finish",
                    "暂不可用 · 请等当前工作结束",
                ))
            }
            "/thinking" if self.active && self.anthropic => Some(ui_text(
                "Unavailable · wait for the current work to finish",
                "暂不可用 · 请等当前工作结束",
            )),
            "/plan" if self.active && !self.plan => Some(ui_text(
                "Unavailable · use /plan status until work finishes",
                "暂不可用 · 工作结束前可用 /plan status 查看进度",
            )),
            "/steer" if self.attached => Some(ui_text(
                "Unavailable · detach files before sending guidance",
                "暂不可用 · 请先移除附件再补充指引",
            )),
            "/retry" if !self.retry => Some(ui_text(
                "Unavailable · no input needs confirmation",
                "暂不可用 · 没有待确认的输入",
            )),
            _ => None,
        }
    }

    pub(super) fn selected_reason(self, input: &str, selection: usize) -> Option<&'static str> {
        let command = command_completion(input, selection).or_else(|| {
            let (name, _) = input.split_once(' ')?;
            matches!(name, "/attach" | "/attach-lines" | "/detach").then_some(name)
        })?;
        self.disabled(command)
    }
}

pub(super) fn command_menu_active(input: &str) -> bool {
    !command_matches(input).is_empty()
}

pub(super) fn command_match_count(input: &str) -> usize {
    command_matches(input).len()
}

pub(super) fn command_completion(input: &str, selection: usize) -> Option<&'static str> {
    command_matches(input)
        .get(selection)
        .map(|command| command.name)
}

pub(super) fn completion_menu_active(
    input: &str,
    cursor: usize,
    files: &[String],
    attachments: &[InputAttachmentSelection],
) -> bool {
    command_menu_active(input) || !file_matches(input, cursor, files, attachments).is_empty()
}

pub(super) fn completion_match_count(
    input: &str,
    cursor: usize,
    files: &[String],
    attachments: &[InputAttachmentSelection],
) -> usize {
    let commands = command_match_count(input);
    if commands > 0 {
        commands
    } else {
        file_matches(input, cursor, files, attachments).len()
    }
}

pub(super) fn file_completion(
    input: &str,
    cursor: usize,
    files: &[String],
    attachments: &[InputAttachmentSelection],
    selection: usize,
) -> Option<(usize, usize, String)> {
    let path = file_matches(input, cursor, files, attachments)
        .get(selection)?
        .to_string();
    if let Some((start, _)) = slash_path_token(input, cursor, "/attach")
        .or_else(|| attachment_lines_path_token(input, cursor))
        .or_else(|| slash_path_token(input, cursor, "/detach"))
    {
        let replacement = shlex::try_quote(&path)
            .expect("file paths cannot contain NUL bytes")
            .into_owned()
            + " ";
        return Some((start, input.len(), replacement));
    }
    let (start, _) = file_token(input, cursor)?;
    let mut end = input[cursor..]
        .find(char::is_whitespace)
        .map_or(input.len(), |offset| cursor + offset);
    if input[end..].starts_with(' ') {
        end += 1;
    }
    Some((start, end, format!("@{path} ")))
}

fn slash_path_token<'a>(input: &'a str, cursor: usize, command: &str) -> Option<(usize, &'a str)> {
    input.strip_prefix(command)?.strip_prefix(' ')?;
    let start = command.len() + 1;
    Some((start, input.get(start..cursor)?))
}

fn shell_path_query(value: &str) -> String {
    if let Some(mut words) = shlex::split(value)
        && words.len() == 1
    {
        return words.remove(0);
    }
    let value = value.trim();
    value
        .strip_prefix('\'')
        .or_else(|| value.strip_prefix('"'))
        .unwrap_or(value)
        .to_owned()
}

fn file_matches<'a>(
    input: &str,
    cursor: usize,
    files: &'a [String],
    attachments: &'a [InputAttachmentSelection],
) -> Vec<&'a str> {
    if let Some((_, raw_query)) = slash_path_token(input, cursor, "/attach") {
        let query = shell_path_query(raw_query);
        if files.iter().any(|path| path == &query) {
            return Vec::new();
        }
        ranked_matches(&query, files.iter().map(String::as_str))
    } else if let Some((_, raw_query)) = attachment_lines_path_token(input, cursor) {
        let query = shell_path_query(raw_query);
        if files.iter().any(|path| path == &query) {
            return Vec::new();
        }
        ranked_matches(&query, files.iter().map(String::as_str))
    } else if let Some((_, raw_query)) = slash_path_token(input, cursor, "/detach") {
        let query = shell_path_query(raw_query);
        if attachments
            .iter()
            .any(|attachment| attachment.as_str() == query)
        {
            return Vec::new();
        }
        ranked_matches(
            &query,
            attachments.iter().map(InputAttachmentSelection::as_str),
        )
    } else if let Some((_, query)) = file_token(input, cursor) {
        ranked_matches(query, files.iter().map(String::as_str))
    } else {
        Vec::new()
    }
}

pub(super) fn attachment_path_active(input: &str, cursor: usize) -> bool {
    slash_path_token(input, cursor, "/attach").is_some()
        || attachment_lines_path_token(input, cursor).is_some()
}

pub(super) fn workspace_path_active(input: &str, cursor: usize) -> bool {
    attachment_path_active(input, cursor) || file_token(input, cursor).is_some()
}

fn attachment_lines_path_token(input: &str, cursor: usize) -> Option<(usize, &str)> {
    let command = "/attach-lines ";
    let arguments = input.strip_prefix(command)?;
    let range_end = arguments.find(char::is_whitespace)?;
    let path_offset = arguments[range_end..]
        .find(|character: char| !character.is_whitespace())
        .map_or(arguments.len(), |offset| range_end + offset);
    let start = command.len() + path_offset;
    Some((start, input.get(start..cursor)?))
}

fn ranked_matches<'a>(query: &str, paths: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    if query.is_empty() {
        let mut matches = paths.collect::<Vec<_>>();
        matches.sort_unstable_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        return matches;
    }
    let lowercase_query = query.to_lowercase();
    let mut matches = paths
        .filter_map(|path| {
            path.to_lowercase()
                .find(&lowercase_query)
                .map(|position| (position, path.len(), path))
        })
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then(left.1.cmp(&right.1))
            .then(left.2.cmp(right.2))
    });
    matches.into_iter().map(|(_, _, path)| path).collect()
}

fn attachment_draft_label(selection: &InputAttachmentSelection) -> String {
    if let Some((_, range)) = selection.material_source() {
        return format!(
            "{} [bytes {}..{}]",
            selection.path().display_name(),
            range.start,
            range.end
        );
    }
    match selection.line_range() {
        Some(range) => format!(
            "{} [L{}-L{}]",
            selection.path().display_name(),
            range.start(),
            range.end()
        ),
        None => selection.path().display_name().to_owned(),
    }
}

fn command_matches(input: &str) -> Vec<&'static SlashCommand> {
    command_matches_for_ui(input, chinese_ui())
}

fn command_matches_for_ui(input: &str, zh: bool) -> Vec<&'static SlashCommand> {
    let input = input.trim_start();
    // Let the parser handle the exact alias and explain when /answer is available.
    if !input.starts_with('/')
        || input.contains(char::is_whitespace)
        || matches!(input, "/quit" | "/answer")
    {
        return Vec::new();
    }
    let lowercase_input = input.to_lowercase();
    let mut named = COMMANDS
        .iter()
        .filter(|command| command.name.starts_with(&lowercase_input))
        .collect::<Vec<_>>();
    if !named.is_empty() {
        named.sort_by_key(|command| command.name != input);
        return named;
    }
    let query = lowercase_input.trim_start_matches('/');
    if query.is_empty() {
        return Vec::new();
    }
    let mut matches = COMMANDS
        .iter()
        .filter(|command| {
            command
                .description
                .to_lowercase()
                .split(|character: char| !character.is_alphanumeric())
                .any(|word| word.starts_with(query))
                || (zh && !query.is_ascii() && command.description_zh.contains(query))
        })
        .collect::<Vec<_>>();
    // Prefer inspecting one task over interrupting all of them.
    if "stop".starts_with(query) || (zh && "停止".starts_with(query)) {
        matches.sort_by_key(|command| command.name != "/tasks");
    }
    matches
}

fn command_menu_start(selection: usize, capacity: usize) -> usize {
    let capacity = capacity.max(1);
    selection / capacity * capacity
}

pub(super) fn file_token(input: &str, cursor: usize) -> Option<(usize, &str)> {
    let start = input[..cursor]
        .char_indices()
        .rev()
        .find(|(_, character)| character.is_whitespace())
        .map_or(0, |(index, character)| index + character.len_utf8());
    let query = input[start..cursor].strip_prefix('@')?;
    Some((start, query))
}

#[derive(Clone)]
pub(super) struct RenderSnapshot {
    pub(super) view: Arc<ProductView>,
    pub(super) disclosure: Arc<InvocationDisclosure>,
    pub(super) config_path: String,
    pub(super) config_source: String,
    pub(super) loaded_config_model: String,
    pub(super) loaded_config_settings: crate::cli::SessionDisplaySettings,
    pub(super) saved_settings: Option<crate::cli::SessionDisplaySettings>,
    pub(super) account_profile: Option<codepursuit_core::AccountProfileIdentity>,
    pub(super) input: Arc<String>,
    pub(super) input_cursor: usize,
    pub(super) approval_note_editor: Option<(String, usize, bool, bool)>,
    pub(super) composer_scroll: usize,
    /// Sorted byte ranges in the open denial note, otherwise in the composer.
    pub(super) composer_selection: Vec<Range<usize>>,
    pub(super) attachments: Vec<InputAttachmentSelection>,
    pub(super) composer_draft_status: Option<&'static str>,
    pub(super) recovery_draft_status: Option<&'static str>,
    pub(super) recovery_panel: Option<RecoveryPanel>,
    pub(super) recovery_items: Arc<Vec<codepursuit_storage::RecoveredInput>>,
    pub(super) image_input_supported: Option<bool>,
    pub(super) history_search: Option<String>,
    pub(super) search: Option<super::ConversationSearch>,
    pub(super) sessions: Option<crate::session_picker::SessionPicker>,
    pub(super) model_picker: Option<super::model_picker::ModelPickerSnapshot>,
    pub(super) option_picker: Option<super::option_picker::OptionPickerSnapshot>,
    pub(super) permission_picker: Option<super::permission_picker::PermissionPickerSnapshot>,
    pub(super) scroll_back: usize,
    pub(super) expanded_activity: bool,
    pub(super) expanded_ids: std::collections::HashSet<u64>,
    pub(super) expandable_focus: Option<u64>,
    pub(super) selection: Option<selection::Highlight>,
    pub(super) source: Option<super::source::SourcePanel>,
    pub(super) inspector: Option<InspectorTarget>,
    pub(super) inspector_scroll: u16,
    pub(super) instruction_status_lines: Vec<String>,
    pub(super) usage_snapshot: Option<crate::usage::UsageSnapshot>,
    pub(super) tool_output_page: Option<super::ToolOutputPageView>,
    pub(super) background_task_output_page: Option<super::BackgroundTaskOutputPageView>,
    pub(super) command_selection: usize,
    pub(super) command_mode: CommandMode,
    pub(super) completion_allowed: bool,
    pub(super) can_restore_cleared: bool,
    pub(super) workspace_files: Arc<Vec<String>>,
    pub(super) skills: Option<super::skills::SkillsSnapshot>,
    pub(super) service_status: Option<Arc<Vec<String>>>,
    pub(super) service_status_title: Option<String>,
    pub(super) service_status_scroll: u16,
    pub(super) goal_status: Option<String>,
    pub(super) help: Option<u16>,
    pub(super) notice: Option<String>,
    pub(super) problem: Option<InterfaceProblem>,
    pub(super) interactive_approval: bool,
    pub(super) approval_waiting: bool,
    pub(super) decision: DecisionFrame,
    pub(super) coding_child_prompt: Option<CodingChildPrompt>,
    pub(super) coding_child_response_pending: bool,
    pub(super) can_allow_turn_edits: bool,
    pub(super) can_allow_repeated_mcp_call: bool,
    pub(super) turn_edits_allowed: bool,
    pub(super) live: Option<Arc<ProviderLiveSignal>>,
    pub(super) provider_activity: Option<super::ProviderActivity>,
    pub(super) queued_inputs: VecDeque<super::QueuedInput>,
    pub(super) queue_paused: bool,
    pub(super) process_live: Option<ProcessLiveOutput>,
    pub(super) managed_details: Arc<Vec<ManagedDetail>>,
    pub(super) edit_preview: Option<Arc<super::inspection::EditPreview>>,
    pub(super) changes: Option<ChangesSnapshot>,
    pub(super) rewind_preview: Option<RewindPreviewSnapshot>,
}

#[derive(Clone)]
pub(super) struct RewindPreviewSnapshot {
    pub(super) plan: Arc<crate::RewindPlan>,
    pub(super) scroll: u16,
}

fn process_output_for_tool<'a>(
    snapshot: &'a RenderSnapshot,
    tool: &ToolView,
) -> Option<&'a ProcessLiveOutput> {
    let attempt = snapshot.view.current_attempt.as_ref()?;
    snapshot.process_live.as_ref().filter(|output| {
        attempt.attempt_id == tool.attempt_id
            && matches!(
                &output.owner,
                crate::owner::ProcessOutputOwner::Tool(tool_call_id)
                    if tool_call_id == &tool.tool_call_id
            )
    })
}

#[derive(Default)]
pub(super) struct Renderer {
    transcript: transcript::TranscriptCache,
    search: Option<search::SearchRenderer>,
    interactions: Arc<std::sync::Mutex<Interactions>>,
}

impl Renderer {
    pub(super) fn with_interactions(interactions: Arc<std::sync::Mutex<Interactions>>) -> Self {
        Self {
            interactions,
            ..Self::default()
        }
    }

    pub(super) fn render(&mut self, frame: &mut Frame<'_>, snapshot: &RenderSnapshot) {
        self.render_inner(frame, snapshot);
        style::apply_color_policy(frame.buffer_mut());
    }

    fn render_inner(&mut self, frame: &mut Frame<'_>, snapshot: &RenderSnapshot) {
        if let Some(picker) = &snapshot.sessions {
            picker.render(frame);
            self.publish_interactions(Interactions::default());
            return;
        }
        if let Some(source) = &snapshot.source {
            let [header, body] = source_overlay_areas(frame.area());
            render_header(frame, header, snapshot);
            source.render(frame, body, snapshot.notice.as_deref());
            self.publish_interactions(Interactions::default());
            return;
        }
        self.transcript.sync(&snapshot.view);
        if let Some(search) = &snapshot.search {
            let [header, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)])
                .areas(conversation_area(frame.area()));
            render_header(frame, header, snapshot);
            let mut interactions = Interactions::default();
            if let Some(reader) = &search.reader {
                reader.render(frame, body);
            } else {
                let renderer = self.search.get_or_insert_with(Default::default);
                renderer.render(frame, body, snapshot);
                interactions.search = renderer.target();
            }
            self.publish_interactions(interactions);
            return;
        }
        self.search = None;
        let surface = render_frame(frame, snapshot, &mut self.transcript);
        self.publish_interactions(surface);
    }

    fn publish_interactions(&self, interactions: Interactions) {
        *self
            .interactions
            .lock()
            .expect("TUI interactions lock poisoned") = interactions;
    }
}

struct MainStackLayout {
    composer_enabled: bool,
    header_height: u16,
    transcript_floor: u16,
    action_height: u16,
    queue_height: u16,
    notice_height: u16,
    composer_height: u16,
    footer_height: u16,
}

fn notice_paragraph(notice: &str) -> Paragraph<'static> {
    let lines = notice
        .lines()
        .map(|line| {
            Line::from(vec![
                Span::styled("  • ", style::warning()),
                Span::styled(terminal_text(line).into_owned(), style::body()),
            ])
        })
        .collect::<Vec<_>>();
    Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false })
}

fn main_stack_layout(
    snapshot: &RenderSnapshot,
    action: Option<&detail::ActionCard>,
    area: Rect,
) -> MainStackLayout {
    let composer_enabled = snapshot.recovery_panel.is_none()
        && !snapshot.coding_child_response_pending
        && snapshot.approval_note_editor.is_none()
        && snapshot.inspector.is_none()
        && !action.is_some_and(|action| {
            matches!(action.kind, ActionKind::Approval | ActionKind::Recovery)
        });
    let desired_composer_height = if composer_enabled {
        composer_height_with_attachments(snapshot, area.width)
    } else {
        0
    };
    let desired_action_height = action.map_or(0, |action| action_height(action, area));
    let desired_queue_height =
        if !snapshot.queued_inputs.is_empty() || !snapshot.recovery_items.is_empty() {
            1
        } else {
            0
        };
    let desired_notice_height = snapshot
        .notice
        .as_ref()
        .filter(|_| snapshot.selection.is_none())
        .map(|notice| {
            u16::try_from(notice_paragraph(notice).line_count(area.width)).unwrap_or(u16::MAX)
        })
        .unwrap_or(0)
        .min(2);
    let header_height = area.height.min(1);
    let footer_height = footer_height(area, header_height)
        + u16::from(
            (snapshot.inspector.is_some() || action.is_some() || turn_active(snapshot))
                && area.height > header_height + 1,
        );
    let transcript_floor = if snapshot.recovery_panel.is_some() {
        area.height
            .saturating_sub(header_height + footer_height)
            .min(6)
    } else if action.is_some() {
        // The current action, input, and summaries take precedence; history
        // receives the remaining space without reserving an otherwise empty row.
        0
    } else {
        u16::from(area.height > header_height + footer_height)
    };
    let mut lower_budget = area
        .height
        .saturating_sub(header_height + footer_height + transcript_floor);
    let minimum_composer_height = if snapshot.attachments.is_empty() {
        3
    } else {
        4
    };
    let mut composer_height = desired_composer_height
        .min(minimum_composer_height)
        .min(lower_budget);
    lower_budget -= composer_height;
    let action_height = desired_action_height.min(lower_budget);
    lower_budget -= action_height;
    let composer_extra = (desired_composer_height - composer_height).min(lower_budget);
    composer_height += composer_extra;
    lower_budget -= composer_extra;
    let notice_height = desired_notice_height.min(lower_budget);
    lower_budget -= notice_height;
    let queue_height = desired_queue_height.min(lower_budget);
    MainStackLayout {
        composer_enabled,
        header_height,
        transcript_floor,
        action_height,
        queue_height,
        notice_height,
        composer_height,
        footer_height,
    }
}

fn main_stack_areas(area: Rect, stack: &MainStackLayout) -> [Rect; 8] {
    let menu_height = 0;
    let areas = Layout::vertical([
        Constraint::Length(stack.header_height),
        Constraint::Min(stack.transcript_floor),
        Constraint::Length(stack.action_height),
        Constraint::Length(menu_height),
        Constraint::Length(stack.queue_height),
        Constraint::Length(stack.notice_height),
        Constraint::Length(stack.composer_height),
        Constraint::Length(stack.footer_height),
    ])
    .split(area);
    std::array::from_fn(|index| areas[index])
}

pub(super) struct ActionScrollBounds {
    pub(super) limit: u16,
    pub(super) page_step: u16,
}

pub(super) fn action_scroll_bounds(
    snapshot: &RenderSnapshot,
    terminal_area: Rect,
) -> Option<ActionScrollBounds> {
    if snapshot.sessions.is_some()
        || snapshot.source.is_some()
        || snapshot.search.is_some()
        || snapshot.rewind_preview.is_some()
        || snapshot.changes.is_some()
    {
        return None;
    }
    let action = project_action(snapshot)?;
    let area = conversation_area(terminal_area);
    let stack = main_stack_layout(snapshot, Some(&action), area);
    let action_area = Rect::new(area.x, area.y, area.width, stack.action_height);
    Some(ActionScrollBounds {
        limit: detail::action_scroll_limit(&action, action_area),
        // Leave a small overlap so adjacent pages stay readable when the card
        // contains wrapped lines. The outer border consumes two rows.
        page_step: action_area.height.saturating_sub(3).max(1),
    })
}

pub(super) fn inspector_scroll_limit(
    snapshot: &RenderSnapshot,
    terminal_area: Rect,
    target: InspectorTarget,
) -> u16 {
    let area = conversation_area(terminal_area);
    let action = project_action(snapshot);
    let stack = main_stack_layout(snapshot, action.as_ref(), area);
    let inspector_area = main_stack_areas(area, &stack)[1];
    let (_, lines) = detail::inspector_content(snapshot, target);
    detail::inspector_scroll_limit(&lines, inspector_area)
}

fn render_frame(
    frame: &mut Frame<'_>,
    snapshot: &RenderSnapshot,
    transcript: &mut transcript::TranscriptCache,
) -> Interactions {
    let area = conversation_area(frame.area());
    if let Some(preview) = &snapshot.rewind_preview {
        render_header(
            frame,
            Rect::new(area.x, area.y, area.width, area.height.min(1)),
            snapshot,
        );
        render_rewind_preview(frame, area, preview);
        return Interactions::default();
    }
    // A modal owns the cursor and hit targets. Paint it on the fresh frame
    // so the transcript and composer never show through its margins.
    if let Some((text, cursor, coding_child, expired)) = snapshot.approval_note_editor.as_ref() {
        render_approval_note_editor(
            frame,
            area,
            (text, *cursor, *coding_child, *expired),
            &snapshot.composer_selection,
            snapshot.notice.as_deref(),
        );
        return Interactions {
            decision_visible: approval_note_fits(area),
            ..Default::default()
        };
    }
    if let Some(picker) = &snapshot.permission_picker {
        super::permission_picker::render(frame, area, picker);
        return Interactions {
            decision_visible: super::permission_picker::can_apply(area, picker),
            ..Default::default()
        };
    }
    if let Some(picker) = &snapshot.option_picker {
        render_option_picker(frame, area, picker);
        return Interactions::default();
    }
    if let Some(picker) = &snapshot.model_picker {
        render_model_picker(frame, area, picker);
        return Interactions::default();
    }
    if snapshot.service_status.is_some() {
        render_header(
            frame,
            Rect::new(area.x, area.y, area.width, area.height.min(1)),
            snapshot,
        );
        render_service_status(frame, area, snapshot);
        return Interactions::default();
    }
    if let Some(skills) = &snapshot.skills {
        render_skills(frame, area, skills);
        return Interactions::default();
    }
    if let Some(scroll) = snapshot.help {
        render_help(frame, area, scroll);
        return Interactions::default();
    }
    if let Some(changes) = &snapshot.changes {
        let selected = !changes.matching_files.is_empty();
        let layout = changes_browser_layout(frame.area(), &changes.verifications, selected);
        render_header(frame, layout.header, snapshot);
        render_changes(frame, layout.body, changes);
        if let Some(verification) = layout.verification {
            if selected {
                changes::render_latest_check(frame, verification, changes);
            } else {
                render_verifications(frame, verification, changes);
            }
        }
        render_footer(frame, layout.footer, snapshot, None, false, false);
        return Interactions::default();
    }
    let action = project_action(snapshot);
    let stack = main_stack_layout(snapshot, action.as_ref(), area);
    let composer_enabled = stack.composer_enabled;
    let show_completion = composer_enabled && snapshot.completion_allowed;
    let commands = if show_completion {
        command_matches(snapshot.input.as_str())
    } else {
        Vec::new()
    };
    let slash_path_menu = attachment_path_active(snapshot.input.as_str(), snapshot.input_cursor)
        || slash_path_token(snapshot.input.as_str(), snapshot.input_cursor, "/detach").is_some();
    let files = if show_completion && commands.is_empty() {
        file_matches(
            snapshot.input.as_str(),
            snapshot.input_cursor,
            &snapshot.workspace_files,
            &snapshot.attachments,
        )
    } else {
        Vec::new()
    };
    let menu_items = commands.len().max(files.len());
    // Completion is an anchored popup.  It deliberately does not consume a
    // row in the normal layout, so suggestions never squeeze the transcript.
    let areas = main_stack_areas(area, &stack);

    render_header(frame, areas[0], snapshot);
    let mut recovery_composer = None;
    let surface = if let Some(panel) = &snapshot.recovery_panel {
        recovery_composer = render_recovery_panel(frame, areas[1], snapshot, panel);
        None
    } else if let Some(target) = snapshot.inspector {
        render_inspector(frame, areas[1], snapshot, target);
        None
    } else {
        // The renderer can observe a resize before the owner's Resize event.
        let highlight = snapshot
            .selection
            .as_ref()
            .filter(|highlight| highlight.surface.matches_terminal(frame.area()));
        let surface = if let Some(highlight) = highlight {
            highlight.surface.restore(frame);
            Arc::clone(&highlight.surface)
        } else {
            transcript.render(frame, areas[1], snapshot);
            let mut surface = selection::TranscriptSurface::capture(frame, areas[1]);
            surface.links = transcript.visible_links().to_vec();
            // Mouse selection freezes this surface, so paint keyboard focus afterwards.
            transcript.render_focus(frame, snapshot.expandable_focus);
            Arc::new(surface)
        };
        if let Some(highlight) = highlight {
            surface.paint(frame, highlight.range);
        }
        Some(surface)
    };
    if let Some(action) = &action {
        render_action(frame, areas[2], action, snapshot.inspector_scroll, snapshot);
    }
    let composer = (stack.composer_height > 0)
        .then(|| render_composer(frame, areas[6], snapshot, action.as_ref()));
    let completion = if composer.is_some() && (!commands.is_empty() || !files.is_empty()) {
        let count = commands.len().max(files.len());
        let popup = completion_menu_area(area, areas[6], count.min(MAX_MENU_ITEMS) as u16);
        let selection = snapshot.command_selection.min(count.saturating_sub(1));
        Some(CompletionHit {
            area: popup,
            first: if commands.is_empty() {
                selection.saturating_sub((popup.height as usize).saturating_sub(1))
            } else {
                command_menu_start(selection, popup.height as usize)
            },
        })
    } else {
        None
    };
    if stack.queue_height > 0 {
        render_queue(
            frame,
            areas[4],
            &snapshot.queued_inputs,
            snapshot.queue_paused,
            snapshot.recovery_items.len(),
        );
    }
    if let Some(notice) = &snapshot.notice {
        render_notice_summary(frame, areas[5], notice);
    }
    render_footer(
        frame,
        areas[7],
        snapshot,
        action.as_ref(),
        menu_items > 0,
        !commands.is_empty(),
    );
    if let Some(completion) = completion.as_ref() {
        if !commands.is_empty() {
            render_command_menu(
                frame,
                completion.area,
                &commands,
                snapshot.command_selection.min(commands.len() - 1),
                snapshot.command_mode,
            );
        } else {
            render_file_menu(
                frame,
                completion.area,
                &files,
                snapshot.command_selection.min(files.len() - 1),
                slash_path_menu,
            );
        }
    }
    Interactions {
        decision_visible: action.is_some_and(|action| action.kind == ActionKind::Approval)
            && snapshot.inspector.is_none()
            && snapshot.recovery_panel.is_none()
            && detail::approval_fits(areas[2]),
        transcript: surface,
        search: None,
        composer: recovery_composer
            .or_else(|| composer.filter(|_| snapshot.history_search.is_none())),
        expandables: if snapshot.recovery_panel.is_some() {
            Vec::new()
        } else {
            transcript.expandable_hits().to_vec()
        },
        completion,
    }
}

fn render_notice_summary(frame: &mut Frame<'_>, area: Rect, notice: &str) {
    if area.height == 0 {
        return;
    }
    let full_height = notice_paragraph(notice).line_count(area.width);
    if full_height <= 1 {
        frame.render_widget(notice_paragraph(notice), area);
    } else {
        let first = notice.lines().next().unwrap_or_default();
        let lines = vec![
            Line::from(format!("  • {}", terminal_text(first))),
            Line::from(Span::styled(
                ui_text("  F3 details", "  F3 查看详情"),
                style::muted(),
            )),
        ];
        frame.render_widget(Paragraph::new(lines), area);
    }
}

fn render_recovery_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &RenderSnapshot,
    panel: &RecoveryPanel,
) -> Option<ComposerHit> {
    match panel {
        RecoveryPanel::List { selected, scroll } => {
            let block = Block::default()
                .title(ui_text(" Recovered inputs ", " 恢复的输入 "))
                .borders(Borders::ALL)
                .border_style(style::focus());
            let inner = block.inner(area);
            frame.render_widget(block, area);
            let mut lines = Vec::new();
            if snapshot.recovery_items.is_empty() {
                lines.push(Line::from(ui_text(
                    "No recovered inputs.",
                    "没有可恢复的输入。",
                )));
            }
            for (index, item) in snapshot.recovery_items.iter().enumerate().skip(*scroll) {
                let active = selected.as_ref() == Some(&item.recovery_id);
                let preview: String = item
                    .input
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(usize::from(inner.width))
                    .collect();
                let mut suffix = item.recovery_id.chars().rev().take(8).collect::<Vec<_>>();
                suffix.reverse();
                let short_id: String = suffix.into_iter().collect();
                let text = format!(
                    "{} [{}] {:02}:…{} · {} {} · {}",
                    if active { ">" } else { " " },
                    ui_text(
                        state_label(item.state),
                        match item.state {
                            codepursuit_storage::RecoveredInputState::Pending => "待处理",
                            codepursuit_storage::RecoveredInputState::Unknown => "结果未知",
                            codepursuit_storage::RecoveredInputState::Rejected => "已拒绝",
                        }
                    ),
                    index + 1,
                    short_id,
                    item.attachments.len(),
                    ui_text("attached", "个附件"),
                    terminal_text(&preview)
                );
                lines.push(Line::from(Span::styled(
                    text,
                    if active {
                        style::focus().add_modifier(Modifier::BOLD)
                    } else {
                        style::body()
                    },
                )));
                if active && let Some(reason) = &item.reason {
                    lines.push(Line::from(Span::styled(
                        format!("  {}", terminal_text(reason)),
                        style::warning(),
                    )));
                }
            }
            frame.render_widget(Paragraph::new(lines), inner);
            None
        }
        RecoveryPanel::Edit(editor) => {
            let mut edit_snapshot = snapshot.clone();
            edit_snapshot.input = Arc::clone(&editor.input);
            edit_snapshot.input_cursor = editor.cursor;
            edit_snapshot.attachments = editor.attachments.clone();
            edit_snapshot.composer_scroll = editor.scroll;
            edit_snapshot.composer_selection = editor
                .selection
                .as_ref()
                .filter(|s| Arc::ptr_eq(&s.input, &editor.input) && !s.is_empty())
                .into_iter()
                .map(|s| {
                    let (start, end) = s.range();
                    start..end
                })
                .collect();
            let line_height = u16::from(editor.attachment_line.is_some()).min(area.height);
            let edit_area = Rect::new(
                area.x,
                area.y,
                area.width,
                area.height.saturating_sub(line_height),
            );
            let hit = render_composer(frame, edit_area, &edit_snapshot, None);
            if let Some((line, cursor)) = &editor.attachment_line {
                let line_area = Rect::new(
                    area.x,
                    area.bottom().saturating_sub(1),
                    area.width,
                    line_height,
                );
                let label = ui_text("Attachment: ", "附件 ");
                frame.render_widget(Paragraph::new(format!("{label}{line}")), line_area);
                if line_height > 0 && line_area.width > 0 {
                    let column = unicode_width::UnicodeWidthStr::width(&line[..*cursor])
                        .saturating_add(label.width())
                        .min(line_area.width.saturating_sub(1) as usize);
                    frame.set_cursor_position((line_area.x + column as u16, line_area.y));
                }
            }
            Some(hit)
        }
    }
}

pub(super) fn approval_note_fits(area: Rect) -> bool {
    area.width >= 28 && area.height >= 10
}

fn render_approval_note_editor(
    frame: &mut Frame<'_>,
    area: Rect,
    (text, cursor, coding_child, expired): (&str, usize, bool, bool),
    selections: &[Range<usize>],
    notice: Option<&str>,
) {
    let title = if expired {
        ui_text(
            "Expired approval note · copy if needed",
            "审批已过期 · 可复制拒绝理由",
        )
    } else if coding_child {
        ui_text(
            "Deny coding-child approval with note:",
            "拒绝编程子任务的请求并说明理由",
        )
    } else {
        ui_text("Deny with note:", "拒绝并说明理由")
    };
    let width = area.width.saturating_sub(4).min(100);
    let height = area.height.saturating_sub(4).min(12);
    if !approval_note_fits(area) {
        frame.render_widget(Clear, area);
        if expired {
            frame.render_widget(
                Paragraph::new(ui_text(
                    "Expired note\nEnlarge to view · Esc discard",
                    "理由已过期\n放大查看 · Esc 丢弃",
                ))
                .wrap(Wrap { trim: false }),
                area,
            );
        } else {
            frame.render_widget(
                Paragraph::new(format!(
                    "{title}\n{}",
                    if selections.is_empty() {
                        ui_text("Enlarge terminal · Esc cancel", "请放大终端 · Esc 取消")
                    } else {
                        ui_text(
                            "Enlarge terminal · Esc deselect",
                            "请放大终端 · Esc 取消选择",
                        )
                    }
                ))
                .wrap(Wrap { trim: false }),
                area,
            );
        }
        return;
    }
    let overlay = area.centered(Constraint::Length(width), Constraint::Length(height));
    frame.render_widget(Clear, overlay);
    let block_title = if expired {
        ui_text(" Expired rejection note ", " 已过期的拒绝理由 ")
    } else if coding_child {
        ui_text(
            " Deny coding-child approval with note ",
            " 拒绝子任务并说明理由 ",
        )
    } else {
        ui_text(" Deny with note ", " 拒绝并说明理由 ")
    };
    let mut block = Block::default()
        .title(block_title)
        .borders(Borders::ALL)
        .border_style(style::warning());
    let inner = block.inner(overlay);
    if !expired && !selections.is_empty() {
        block = block.title_bottom(selection_hint(selections.len(), inner.width));
    }
    frame.render_widget(block, overlay);
    let footer_rows = if expired {
        2
    } else {
        1 + u16::from(notice.is_some())
    };
    let [content, footer] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(footer_rows)]).areas(inner);
    let rows = InputRows::new(text, content.width.max(1));
    let (cursor_row, cursor_column) = rows.cursor(cursor.min(text.len()));
    let visible_rows = usize::from(content.height.max(1));
    let first_row = cursor_row.saturating_sub(visible_rows.saturating_sub(1));
    let lines = if text.is_empty() {
        vec![Line::from(Span::styled(
            ui_text(
                "Optional reason for denying this request…",
                "可填写拒绝理由…",
            ),
            style::muted(),
        ))]
    } else {
        rows.lines()
            .skip(first_row)
            .take(visible_rows)
            .map(|line| Line::from(line.to_owned()))
            .collect()
    };
    frame.render_widget(Paragraph::new(lines), content);
    paint_composer_selection(frame, content, &rows, selections, first_row);
    let mut footer_lines = if expired {
        vec![
            Line::from(Span::styled(
                ui_text("Expired · note kept · Esc discard", "已过期 · Esc 丢弃"),
                style::warning(),
            )),
            Line::from(Span::styled(
                ui_text("Copy note if needed", "仍可复制理由"),
                style::muted(),
            )),
        ]
    } else if !selections.is_empty() {
        let hint = if footer.width >= 48 {
            ui_text(
                "Enter deny · Esc deselect · Esc again to go back",
                "Enter 拒绝 · Esc 取消选择 · 再按 Esc 返回",
            )
        } else {
            ui_text("Enter deny  Esc unmark", "Enter 拒绝 Esc 清选区")
        };
        vec![Line::styled(hint, style::body())]
    } else if footer.width < 42 {
        vec![Line::styled(
            ui_text("Enter deny · Esc cancel · Ctrl+J", "Enter 拒绝 · Esc 取消"),
            style::body(),
        )]
    } else {
        vec![Line::from(Span::styled(
            format!(
                "{} · {}/{} {}",
                ui_text(
                    "Enter deny · Ctrl+J newline · Esc cancel",
                    "Enter 拒绝 · Ctrl+J 换行 · Esc 取消"
                ),
                text.len(),
                codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES,
                ui_text("bytes", "字节")
            ),
            style::muted(),
        ))]
    };
    if !expired && let Some(notice) = notice {
        footer_lines.push(Line::from(Span::styled(
            terminal_text(notice).into_owned(),
            style::warning(),
        )));
    }
    frame.render_widget(Paragraph::new(footer_lines), footer);
    if content.width > 0 && content.height > 0 {
        let visible_row = cursor_row.saturating_sub(first_row);
        if visible_row < usize::from(content.height) {
            frame.set_cursor_position((
                content.x + cursor_column.min(usize::from(content.width.saturating_sub(1))) as u16,
                content.y + visible_row as u16,
            ));
        }
    }
}

pub(super) fn approval_note_editor_content_width(area_width: u16) -> u16 {
    area_width
        .saturating_sub(4)
        .min(100)
        .saturating_sub(2)
        .max(1)
}

fn render_option_picker(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &super::option_picker::OptionPickerSnapshot,
) {
    let width = area.width.saturating_sub(2).min(82);
    let description_text = Paragraph::new(snapshot.description.as_str()).wrap(Wrap { trim: false });
    let description_lines = description_text.line_count(width.saturating_sub(2)).max(1) as u16;
    let height = area.height.saturating_sub(2).min(
        (snapshot.options.len() as u16)
            .saturating_add(description_lines)
            .saturating_add(4)
            .max(6),
    );
    if width < 24 || height < 6 {
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(format!(
                "{}{}",
                snapshot.title,
                ui_text(
                    ": enlarge terminal · Esc/Ctrl+C cancel",
                    " · 请放大终端 · Esc/Ctrl+C 取消"
                )
            )),
            area,
        );
        return;
    }
    let overlay = area.centered(Constraint::Length(width), Constraint::Length(height));
    frame.render_widget(Clear, overlay);
    let block = Block::default()
        .title(format!(" {} ", snapshot.title))
        .borders(Borders::ALL)
        .border_style(style::warning());
    let inner = block.inner(overlay);
    frame.render_widget(block, overlay);
    let [description, list, footer] = Layout::vertical([
        Constraint::Length(description_lines),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    frame.render_widget(description_text.style(style::muted()), description);
    let selected = snapshot.selected;
    let capacity = list.height as usize;
    let start = selected.saturating_sub(capacity.saturating_sub(1));
    let lines = snapshot
        .options
        .iter()
        .enumerate()
        .skip(start)
        .take(capacity)
        .map(|(index, option)| {
            let selected_style = index == selected;
            let style = if selected_style {
                style::selected().add_modifier(Modifier::BOLD)
            } else if option.value == snapshot.current {
                style::success().add_modifier(Modifier::BOLD)
            } else {
                style::body()
            };
            let marker = if option.value == snapshot.current {
                "●"
            } else {
                " "
            };
            let cursor = if selected_style { ">" } else { " " };
            let mut text = format!("{cursor}{marker} {} · {}", option.value, option.label);
            if option.value == "auto"
                && option.label == crate::response_language::ResponseLanguage::Auto.label()
                && text.width() > usize::from(list.width)
            {
                text = format!("{cursor}{marker} {}", option.label);
            }
            Line::from(Span::styled(text, style)).style(style)
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), list);
    frame.render_widget(
        Paragraph::new(if footer.width < 41 {
            ui_text("↑↓ · Enter apply · Esc", "↑↓ · Enter 应用 · Esc")
        } else {
            ui_text(
                "↑↓ move · Enter apply · Esc/Ctrl+C cancel",
                "↑↓ 选择 · Enter 应用 · Esc/Ctrl+C 取消",
            )
        })
        .style(style::muted()),
        footer,
    );
}

fn render_model_picker(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &super::model_picker::ModelPickerSnapshot,
) {
    let width = area.width.saturating_sub(2).min(96);
    let height = area.height.saturating_sub(2).min(18);
    if width < 18 || height < 5 {
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(ui_text(
                "Models: enlarge terminal · Esc cancel",
                "模型 · 请放大终端 · Esc 取消",
            )),
            area,
        );
        return;
    }
    let overlay = area.centered(Constraint::Length(width), Constraint::Length(height));
    frame.render_widget(Clear, overlay);
    let block = Block::default()
        .title(ui_text(
            " Models · reported API limits ",
            " 模型 · API 报告的上限 ",
        ))
        .borders(Borders::ALL)
        .border_style(style::focus());
    let inner = block.inner(overlay);
    frame.render_widget(block, overlay);
    let selected = snapshot.selected;
    let selected_model = snapshot.models.get(selected);
    let mut detail_lines = selected_model
        .map(crate::model_settings::reported_model_limit_lines)
        .unwrap_or_else(|| vec![ui_text("limits (tokens): unknown", "用量上限未知").to_owned()]);
    if snapshot.anthropic_messages {
        detail_lines.push(format!(
            "Model images: {}",
            crate::model_settings::image_input_support_label(
                selected_model.and_then(|model| model.anthropic_image_input_supported)
            )
        ));
    }
    let detail_height = detail_lines
        .len()
        .min(usize::from(inner.height.saturating_sub(3))) as u16;
    let [search, detail, list, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(detail_height),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    let query = if snapshot.query.is_empty() {
        ui_text("type to filter", "输入关键词筛选").to_owned()
    } else {
        super::model_picker::safe_model_text(&snapshot.query)
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(ui_text(" Filter: ", " 筛选 "), style::muted()),
            Span::styled(query, style::body()),
        ])),
        search,
    );
    if detail.height > 0 {
        frame.render_widget(
            Paragraph::new(detail_lines.join("\n"))
                .style(style::muted())
                .wrap(Wrap { trim: false }),
            detail,
        );
    }
    let capacity = list.height as usize;
    let start = selected.saturating_sub(capacity.saturating_sub(1));
    let lines = if snapshot.models.is_empty() {
        vec![Line::from(Span::styled(
            ui_text("  No matching models.", "  没有匹配的模型。"),
            style::muted(),
        ))]
    } else {
        snapshot
            .models
            .iter()
            .enumerate()
            .skip(start)
            .take(capacity)
            .map(|(index, model)| {
                let selected_style = index == selected;
                let style = if selected_style {
                    style::selected().add_modifier(Modifier::BOLD)
                } else if model.id == snapshot.current_model {
                    style::success().add_modifier(Modifier::BOLD)
                } else {
                    style::body()
                };
                let marker = if model.id == snapshot.current_model {
                    "●"
                } else {
                    " "
                };
                let id = super::model_picker::safe_model_text(&model.id);
                let label = model
                    .name
                    .as_deref()
                    .map(super::model_picker::safe_model_text);
                let mut spans = vec![Span::styled(
                    format!("{}{marker} ", if selected_style { ">" } else { " " }),
                    style,
                )];
                if let Some(label) = label {
                    spans.push(Span::styled(label, style));
                    spans.push(Span::styled(" · ", style));
                }
                spans.push(Span::styled(id, style));
                Line::from(spans).style(style)
            })
            .collect::<Vec<_>>()
    };
    frame.render_widget(Paragraph::new(lines), list);
    frame.render_widget(
        Paragraph::new(if footer.width < 52 {
            ui_text("↑↓ · Enter choose · Esc", "↑↓ · Enter 选择 · Esc")
        } else {
            ui_text(
                "↑↓ move · type to filter · Enter choose · Esc cancel",
                "↑↓ 移动 · 输入筛选 · Enter 选择 · Esc 取消",
            )
        })
        .style(style::muted())
        .wrap(Wrap { trim: false }),
        footer,
    );
}

fn render_header(frame: &mut Frame<'_>, area: Rect, snapshot: &RenderSnapshot) {
    let workspace = snapshot
        .disclosure
        .workspace
        .root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    let (phase, phase_style) = phase(snapshot);
    let phase_width = if phase == "Ready" {
        0
    } else {
        UnicodeWidthStr::width(phase) as u16
    };
    let [mut left, right] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(phase_width)]).areas(area);
    // Leave a gap before the phase even when the workspace fills its last cell.
    left.width = left.width.saturating_sub(u16::from(phase_width > 0));
    let mut spans = vec![Span::styled(" ◆ ", style::focus())];
    let brand_space = usize::from(left.width).saturating_sub(workspace.width().min(9));
    if brand_space >= " ◆ CP  ".width() {
        let brand = if brand_space >= " ◆ CodePursuit  ".width() {
            "CodePursuit"
        } else {
            "CP"
        };
        spans.push(Span::styled(brand, style::emphasis()));
        spans.push(Span::raw("  "));
    }
    spans.push(Span::styled(workspace.to_owned(), style::body()));
    frame.render_widget(Paragraph::new(Line::from(spans)), left);
    if phase != "Ready" {
        frame.render_widget(
            Paragraph::new(phase)
                .alignment(Alignment::Right)
                .style(phase_style.add_modifier(Modifier::BOLD)),
            right,
        );
    }
}

fn render_command_menu(
    frame: &mut Frame<'_>,
    area: Rect,
    commands: &[&SlashCommand],
    selection: usize,
    mode: CommandMode,
) {
    let capacity = area.height as usize;
    let start = command_menu_start(selection, capacity);
    let lines = commands
        .iter()
        .enumerate()
        .skip(start)
        .take(capacity)
        .map(|(index, command)| {
            let style = if index == selection {
                style::selected().add_modifier(Modifier::BOLD)
            } else {
                style::body()
            };
            Line::from(vec![
                Span::styled(
                    format!(
                        "{} {:<12} ",
                        if index == selection { ">" } else { " " },
                        command.name
                    ),
                    style,
                ),
                Span::styled(
                    mode.disabled(command.name)
                        .unwrap_or_else(|| ui_text(command.description, command.description_zh)),
                    style,
                ),
            ])
            .style(style)
        })
        .collect::<Vec<_>>();
    frame.render_widget(Clear, area);
    paint_completion_selection(frame, area, selection.saturating_sub(start));
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_file_menu(
    frame: &mut Frame<'_>,
    area: Rect,
    files: &[&str],
    selection: usize,
    slash_path_menu: bool,
) {
    let capacity = area.height as usize;
    let start = selection.saturating_sub(capacity.saturating_sub(1));
    let lines = files
        .iter()
        .enumerate()
        .skip(start)
        .take(capacity)
        .map(|(index, path)| {
            let style = if index == selection {
                style::selected().add_modifier(Modifier::BOLD)
            } else {
                style::body()
            };
            Line::from(Span::styled(
                if slash_path_menu {
                    format!("{} {path}", if index == selection { ">" } else { " " })
                } else {
                    format!("{} @{path}", if index == selection { ">" } else { " " })
                },
                style,
            ))
            .style(style)
        })
        .collect::<Vec<_>>();
    frame.render_widget(Clear, area);
    paint_completion_selection(frame, area, selection.saturating_sub(start));
    frame.render_widget(Paragraph::new(lines), area);
}

fn completion_menu_area(area: Rect, composer_frame: Rect, item_count: u16) -> Rect {
    // The popup ends at the composer frame's top border, leaving that row visible.
    let bottom = composer_frame.y;
    let height = item_count
        .min(MAX_MENU_ITEMS as u16)
        .min(bottom.saturating_sub(area.y));
    let width = composer_frame.width.min(area.width);
    let x = composer_frame
        .x
        .min(area.x.saturating_add(area.width.saturating_sub(width)));
    Rect::new(x, bottom.saturating_sub(height), width, height)
}

fn paint_completion_selection(frame: &mut Frame<'_>, area: Rect, row: usize) {
    if row >= usize::from(area.height) {
        return;
    }
    let y = area.y + row as u16;
    for column in area.x..area.x.saturating_add(area.width) {
        if let Some(cell) = frame.buffer_mut().cell_mut((column, y)) {
            cell.set_style(style::selected());
        }
    }
}

fn render_queue(
    frame: &mut Frame<'_>,
    area: Rect,
    queued: &VecDeque<super::QueuedInput>,
    paused: bool,
    recovered: usize,
) {
    frame.render_widget(
        Paragraph::new(format!(
            "  {} {}{} · {} {} · F4",
            ui_text("Queued", "排队"),
            queued.len(),
            if paused {
                ui_text(" (paused)", "（已暂停）")
            } else {
                ""
            },
            ui_text("Recover", "可恢复"),
            recovered
        ))
        .style(style::emphasis()),
        area,
    );
}

fn render_composer(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &RenderSnapshot,
    action: Option<&detail::ActionCard>,
) -> ComposerHit {
    let answering = action.is_some_and(|action| action.kind == ActionKind::Question);
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(style::border());
    if let DecisionFrame::Dictation(mode) = snapshot.decision {
        block = block.title(mode.title()).border_style(style::focus());
    }
    if let Some(RecoveryPanel::Edit(editor)) = &snapshot.recovery_panel {
        block = block
            .title(format!(
                " {} {} ",
                ui_text("Editing recovered", "编辑恢复的输入"),
                editor.id
            ))
            .border_style(style::focus());
    }
    let inner = block.inner(area);
    if snapshot.recovery_panel.is_none() && !snapshot.composer_selection.is_empty() {
        block = block.title_bottom(selection_hint(
            snapshot.composer_selection.len(),
            inner.width,
        ));
    }
    frame.render_widget(block, area);
    let placeholder = if snapshot.input.is_empty() {
        if snapshot.approval_waiting {
            ui_text(
                "Keep typing · F2 review approval",
                "可继续输入 · F2 查看审批",
            )
        } else if answering {
            ui_text("Type your answer…", "输入回答…")
        } else if turn_active(snapshot) {
            ui_text(
                "Queue a message for the next Turn…",
                "输入下一轮要发送的消息…",
            )
        } else if inner.width < 48 {
            ui_text("Ask CodePursuit…", "向 CodePursuit 提问…")
        } else {
            ui_text(
                "Ask CodePursuit to change, inspect, or explain…",
                "让 CodePursuit 修改、检查或解释代码…",
            )
        }
    } else {
        ""
    };
    let rows = InputRows::new(snapshot.input.as_str(), inner.width.saturating_sub(2));
    let attachment_lines = if snapshot.attachments.is_empty() {
        Vec::new()
    } else {
        let material_bytes: usize = snapshot
            .attachments
            .iter()
            .filter_map(InputAttachmentSelection::material_source)
            .map(|(_, range)| range.end - range.start)
            .sum();
        let prefix = if material_bytes == 0 {
            "  📎 ".to_owned()
        } else {
            format!("  📎 {material_bytes} material bytes · ")
        };
        vec![Line::from(vec![
            Span::styled(prefix, style::warning()),
            Span::styled(
                snapshot
                    .attachments
                    .iter()
                    .map(|selection| terminal_text(&attachment_draft_label(selection)).into_owned())
                    .collect::<Vec<_>>()
                    .join(", "),
                style::body(),
            ),
        ])]
    };
    let mut lines = attachment_lines;
    if !snapshot.attachments.is_empty() && anthropic_messages_session(snapshot) {
        lines.push(Line::from(Span::styled(
            format!(
                "  {}",
                crate::model_settings::model_images_status(snapshot.image_input_supported)
            ),
            style::muted(),
        )));
    }
    if snapshot.input.is_empty() {
        let hint = match snapshot.history_search.as_deref() {
            Some(search) => Span::styled(search, style::body()),
            None if snapshot.approval_waiting => Span::styled(placeholder, style::muted()),
            None => Span::styled(placeholder, style::muted().add_modifier(Modifier::DIM)),
        };
        lines.push(Line::from(vec![Span::styled("› ", style::focus()), hint]));
    } else {
        lines.extend(rows.lines().enumerate().map(|(index, line)| {
            Line::from(vec![
                Span::styled(if index == 0 { "› " } else { "  " }, style::focus()),
                Span::raw(line.to_owned()),
            ])
        }));
    }
    let prefix_rows = composer_prefix_rows(snapshot);
    let text = Text::from(lines);
    let (cursor_row, cursor_column) = rows.cursor(snapshot.input_cursor);
    let cursor_row = cursor_row + prefix_rows;
    let content_height = rows.len().saturating_add(prefix_rows);
    let max_content_scroll = content_height.saturating_sub(inner.height as usize);
    let cursor_scroll = cursor_row
        .saturating_sub(inner.height.saturating_sub(1) as usize)
        .min(max_content_scroll);
    let scroll = if snapshot.composer_scroll == usize::MAX {
        cursor_scroll
    } else {
        snapshot.composer_scroll.min(max_content_scroll)
    };
    frame.render_widget(
        Paragraph::new(text).scroll((scroll.min(u16::MAX as usize) as u16, 0)),
        inner,
    );
    let labels = prefix_rows
        .saturating_sub(scroll)
        .min(usize::from(inner.height)) as u16;
    let body = Rect::new(
        inner.x.saturating_add(2),
        inner.y + labels,
        inner.width.saturating_sub(2),
        inner.height - labels,
    );
    paint_composer_selection(
        frame,
        body,
        &rows,
        &snapshot.composer_selection,
        scroll.saturating_sub(prefix_rows),
    );
    if inner.width > 0 && inner.height > 0 {
        let visible_cursor_row = cursor_row.saturating_sub(scroll);
        let cursor_visible = cursor_row >= scroll && visible_cursor_row < usize::from(inner.height);
        if cursor_visible {
            frame.set_cursor_position((
                inner.x + (cursor_column + 2).min(inner.width.saturating_sub(1) as usize) as u16,
                inner.y + visible_cursor_row as u16,
            ));
        }
    }
    ComposerHit {
        area: inner,
        input: Arc::clone(&snapshot.input),
        scroll: scroll.min(u16::MAX as usize),
        prefix_rows,
    }
}

fn selection_hint(count: usize, width: u16) -> Line<'static> {
    let mut label = if chinese_ui() {
        format!(" 已选 {count} 段 ")
    } else {
        format!(" {count} selected ")
    };
    for keys in [
        ui_text(
            "· Alt+M pin, move, Shift+←/→ add · Ctrl+_ undo · Esc deselect ",
            "· Alt+M 固定后移动 · Shift+←/→ 再选 · Ctrl+_ 撤销 · Esc 取消选择 ",
        ),
        ui_text(
            "· Alt+M pin · Ctrl+_ undo · Esc deselect ",
            "· Alt+M 固定 · Ctrl+_ 撤销 · Esc 取消选择 ",
        ),
        "· Alt+M · Ctrl+_ · Esc ",
        "· Alt+M ",
    ] {
        if label.width() + keys.width() <= usize::from(width) {
            label.push_str(keys);
            break;
        }
    }
    Line::styled(label, style::emphasis())
}

fn paint_composer_selection(
    frame: &mut Frame<'_>,
    area: Rect,
    rows: &InputRows<'_>,
    selections: &[Range<usize>],
    first_row: usize,
) {
    if selections.is_empty() || area.is_empty() {
        return;
    }
    let buffer = frame.buffer_mut();
    let mut remaining = selections.iter().peekable();
    let mut visible = rows.ranges().zip(rows.lines()).skip(first_row).peekable();
    for row in area.rows() {
        let Some((range, line)) = visible.next() else {
            break;
        };
        let mut x = row.x;
        for (offset, grapheme) in line.grapheme_indices(true) {
            let absolute = range.start + offset;
            while remaining.next_if(|r| r.end <= absolute).is_some() {}
            let Some(selection) = remaining.peek() else {
                return;
            };
            let end = x.saturating_add(grapheme.width() as u16).min(row.right());
            if selection.start < absolute + grapheme.len() {
                for column in x..end {
                    buffer[(column, row.y)].set_style(style::selected());
                }
            }
            x = end;
        }
        // Only hard line breaks occupy a byte between consecutive rows.
        if x < row.right()
            && visible
                .peek()
                .is_some_and(|(next, _)| next.start > range.end)
        {
            while remaining.next_if(|span| span.end <= range.end).is_some() {}
            if remaining
                .peek()
                .is_some_and(|span| span.contains(&range.end))
            {
                buffer[(x, row.y)].set_style(style::selected());
            }
        }
    }
}

fn render_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &RenderSnapshot,
    action: Option<&detail::ActionCard>,
    menu_open: bool,
    command_menu_open: bool,
) {
    let mut left = if let DecisionFrame::Dictation(mode) = snapshot.decision {
        mode.hint().to_owned()
    } else if let Some(panel) = &snapshot.recovery_panel {
        match panel {
            RecoveryPanel::Edit(editor) if editor.attachment_line.is_some() => {
                ui_text(" Enter command · Esc back", " Enter 执行命令 · Esc 返回").to_owned()
            }
            RecoveryPanel::Edit(_) => ui_text(
                " Enter save · Esc cancel · Ctrl+J newline · Tab attachments",
                " Enter 保存 · Esc 取消 · Ctrl+J 换行 · Tab 附件",
            )
            .to_owned(),
            RecoveryPanel::List { selected, .. } => {
                let state = selected
                    .as_ref()
                    .and_then(|id| {
                        snapshot
                            .recovery_items
                            .iter()
                            .find(|item| &item.recovery_id == id)
                    })
                    .map(|item| item.state);
                match state {
                    Some(codepursuit_storage::RecoveredInputState::Rejected) => ui_text(
                        " Enter edit · s send · Del delete · y copy · i details · Esc back",
                        " Enter 编辑 · s 发送 · Del 删除 · y 复制 · i 详情 · Esc 返回",
                    )
                    .to_owned(),
                    Some(codepursuit_storage::RecoveredInputState::Unknown) => ui_text(
                        " Enter view · c check · y copy · Esc back",
                        " Enter 查看 · c 核对 · y 复制 · Esc 返回",
                    )
                    .to_owned(),
                    _ => ui_text(
                        " Enter view · y copy · Esc back",
                        " Enter 查看 · y 复制 · Esc 返回",
                    )
                    .to_owned(),
                }
            }
        }
    } else if snapshot
        .approval_note_editor
        .as_ref()
        .is_some_and(|(_, _, _, expired)| *expired)
    {
        ui_text(
            " Esc discard note · copy if needed",
            " Esc 丢弃理由 · 可先复制",
        )
        .to_owned()
    } else if snapshot.approval_note_editor.is_some() {
        ui_text(
            " Enter deny · Ctrl+J newline · Esc cancel · paste supported",
            " Enter 拒绝 · Ctrl+J 换行 · Esc 取消 · 可粘贴",
        )
        .to_owned()
    } else if snapshot.history_search.is_some() {
        ui_text(
            " Ctrl+R earlier · Enter edit · Esc restore draft",
            " Ctrl+R 更早记录 · Enter 编辑 · Esc 恢复草稿",
        )
        .to_owned()
    } else if let Some(changes) = &snapshot.changes {
        if changes.filter_editing {
            ui_text(
                " Type to filter · Enter browse · Ctrl+U clear · Esc reset",
                " 输入筛选 · Enter 浏览 · Ctrl+U 清空 · Esc 重置",
            )
            .to_owned()
        } else {
            let checks = if changes.verifications.is_empty() {
                ""
            } else {
                ui_text(" · v checks", " · v 检查")
            };
            if area.width < 60 {
                format!(
                    "{}{checks} · Esc",
                    ui_text(" ↑↓ file · Pg diff", " ↑↓ 文件 · Pg 差异")
                )
            } else {
                format!(
                    "{}{checks} · Esc {}",
                    ui_text(
                        " ↑↓ file · PgUp/PgDn diff · / filter",
                        " ↑↓ 文件 · PgUp/PgDn 差异 · / 筛选"
                    ),
                    ui_text("back", "返回")
                )
            }
        }
    } else if snapshot.inspector.is_some() {
        ui_text(
            " [ / ] activity · PgUp/PgDn scroll · Esc close",
            " [ / ] 切换活动 · PgUp/PgDn 滚动 · Esc 关闭",
        )
        .to_owned()
    } else if snapshot.coding_child_response_pending {
        ui_text(
            "Waiting for child response · Esc interrupt",
            "等待子任务回复 · Esc 中断",
        )
        .to_owned()
    } else if menu_open {
        if let Some(reason) = snapshot
            .command_mode
            .selected_reason(&snapshot.input, snapshot.command_selection)
        {
            if command_menu_open {
                ui_text(
                    " Esc close · ↑↓ move · PgUp/Dn page",
                    " Esc 关闭 · ↑↓ 移动 · PgUp/Dn 翻页",
                )
                .to_owned()
            } else {
                format!(" Esc {} · {reason}", ui_text("close", "关闭"))
            }
        } else if area.width < 48 {
            if snapshot.approval_waiting {
                ui_text(" Tab/Enter · Esc · F2 review", " Tab/Enter · Esc · F2 审批").to_owned()
            } else {
                ui_text(
                    " ↑↓ move · Tab/Enter choose · Esc",
                    " ↑↓ 移动 · Tab/Enter 选择 · Esc",
                )
                .to_owned()
            }
        } else if command_menu_open {
            ui_text(
                " Esc close · ↑↓ move · PgUp/Dn page · Tab/Enter",
                " Esc 关闭 · ↑↓ 移动 · PgUp/Dn 翻页 · Tab/Enter",
            )
            .to_owned()
        } else if snapshot.approval_waiting {
            ui_text(
                " Esc close · Tab/Enter choose · F2 review approval",
                " Esc 关闭 · Tab/Enter 选择 · F2 查看审批",
            )
            .to_owned()
        } else {
            ui_text(
                " Esc close · ↑↓ select · Tab/Enter choose",
                " Esc 关闭 · ↑↓ 移动 · Tab/Enter 选择",
            )
            .to_owned()
        }
    } else if snapshot.approval_waiting {
        if area.width < 60 {
            ui_text(
                " F2 review approval · Draft kept",
                " F2 查看审批 · 草稿保留",
            )
            .to_owned()
        } else {
            ui_text(
                " F2 review approval · Keep typing · Enter keeps your draft",
                " F2 查看审批 · 可继续输入 · Enter 保留草稿",
            )
            .to_owned()
        }
    } else if matches!(snapshot.decision, DecisionFrame::Approval(_)) && area.width < 52 {
        if area.width < 32 {
            ui_text(" Esc back · Enlarge", " Esc 返回 · 请放大终端").to_owned()
        } else if snapshot.can_allow_repeated_mcp_call {
            ui_text(
                " Y once · N deny · R note · P repeat",
                " Y仅一次 N拒绝 R附言拒绝 P重复",
            )
            .to_owned()
        } else if snapshot.can_allow_turn_edits {
            ui_text(
                " Y once · N deny · R note · A edits",
                " Y仅一次 N拒绝 R附言拒绝 A编辑",
            )
            .to_owned()
        } else {
            ui_text(
                " Y once · N deny · R note",
                " Y 仅一次 · N 拒绝 · R 附言拒绝",
            )
            .to_owned()
        }
    } else if snapshot.coding_child_prompt.is_some() {
        ui_text(
            " Y/Enter once · N deny · R note · Esc back · PgUp/PgDn preview",
            " Y/Enter 仅一次 · N 拒绝 · R 附言拒绝 · Esc 返回 · PgUp/PgDn 预览",
        )
        .to_owned()
    } else if action.is_some_and(|action| action.kind == ActionKind::PermissionReview) {
        if area.width < 90 {
            ui_text(
                " PgUp/Dn · Ctrl+O inspect · Automatic review · Esc",
                " PgUp/Dn · Ctrl+O 详情 · 自动审核 · Esc",
            )
            .to_owned()
        } else {
            ui_text(
                " Automatic review · Esc · PgUp/Dn · Ctrl+O inspect",
                " 自动审核 · Esc · PgUp/Dn · Ctrl+O 详情",
            )
            .to_owned()
        }
    } else if action.is_some_and(|action| action.kind == ActionKind::Approval) {
        if snapshot.interactive_approval && snapshot.can_allow_repeated_mcp_call {
            if area.width < 72 {
                ui_text(
                    " Y allow once · P repeat to close · N deny · R note",
                    " Y 仅一次 · P 关闭前可重复 · N 拒绝 · R 附言拒绝",
                )
                .to_owned()
            } else if area.width < 90 {
                ui_text("PgUp/Dn · Ctrl+O inspect · Y/Enter once · P repeat until close · N deny · R note", "Y/Enter 仅一次 · P 关闭前可重复 · N 拒绝 · R 附言拒绝 · PgUp/Dn · Ctrl+O")
                    .to_owned()
            } else {
                ui_text(" Y/Enter once · P repeat until close · N deny · R note · Esc back · PgUp/Dn · Ctrl+O inspect", " Y/Enter 仅一次 · P 关闭前可重复 · N 拒绝 · R 附言拒绝 · Esc 返回 · PgUp/Dn · Ctrl+O 详情")
                    .to_owned()
            }
        } else if snapshot.interactive_approval && snapshot.can_allow_turn_edits {
            if area.width < 72 {
                ui_text(
                    " Y allow once · A edits · N deny · R note",
                    " Y 仅一次 · A 本轮编辑 · N 拒绝 · R 附言拒绝",
                )
                .to_owned()
            } else if area.width < 90 {
                ui_text(
                    " PgUp/Dn · Ctrl+O inspect · Y/Enter once · A edits · N deny · R note",
                    " Y/Enter 仅一次 · A 本轮编辑 · N 拒绝 · R 附言拒绝 · PgUp/Dn · Ctrl+O",
                )
                .to_owned()
            } else {
                ui_text(" Y/Enter once · A edits · N deny · R deny with note · Esc back · PgUp/Dn · Ctrl+O inspect", " Y/Enter 仅一次 · A 本轮编辑 · N 拒绝 · R 附言拒绝 · Esc 返回 · PgUp/Dn · Ctrl+O 详情")
                    .to_owned()
            }
        } else if snapshot.interactive_approval {
            if area.width < 72 {
                ui_text(
                    " Y allow once · N deny · R deny with note",
                    " Y 仅允许一次 · N 拒绝 · R 拒绝并说明理由",
                )
                .to_owned()
            } else if area.width < 90 {
                ui_text(" PgUp/Dn · Ctrl+O inspect · Y/Enter once · N deny · R deny with note · Esc back", " Y/Enter 仅允许一次 · N 拒绝 · R 附言拒绝 · Esc 返回 · PgUp/Dn · Ctrl+O")
                    .to_owned()
            } else {
                ui_text(" Y/Enter once · N deny · R deny with note · Esc back · PgUp/Dn · Ctrl+O inspect", " Y/Enter 仅允许一次 · N 拒绝 · R 拒绝并说明理由 · Esc 返回 · PgUp/Dn · Ctrl+O 详情")
                    .to_owned()
            }
        } else if area.width < 40 {
            ui_text(" Ctrl+Q leave · Esc cancel", " Ctrl+Q 退出 · Esc 取消").to_owned()
        } else if area.width < 72 {
            ui_text(
                " Ctrl+Q leave pending · Esc cancel turn",
                " Ctrl+Q 保留待审批项 · Esc 取消本轮",
            )
            .to_owned()
        } else {
            ui_text(
                " Ctrl+Q leave pending · Esc cancel turn · Ctrl+O inspect · PgUp/Dn",
                " Ctrl+Q 保留待审批项 · Esc 取消本轮 · Ctrl+O 详情 · PgUp/Dn",
            )
            .to_owned()
        }
    } else if action.is_some_and(|action| action.kind == ActionKind::Recovery) {
        ui_text(
            " Ctrl+O inspect · Esc · PgUp/Dn",
            " Ctrl+O 详情 · Esc · PgUp/Dn 翻页",
        )
        .to_owned()
    } else if action.is_some_and(|action| action.kind == ActionKind::Question) {
        match area.width {
            0..=22 => " Enter · PgUp/Dn",
            23..=31 => ui_text(" Enter answer · PgUp/Dn", " Enter 回答 · PgUp/Dn"),
            32..=49 => ui_text(
                " Enter answer · PgUp/Dn question",
                " Enter 回答 · PgUp/Dn 阅读问题",
            ),
            50..=119 => ui_text(
                " Enter answer · PgUp/Dn question · Ctrl+J · Ctrl+G",
                " Enter 回答 · PgUp/Dn 看问题 · Ctrl+J · Ctrl+G",
            ),
            _ => ui_text(
                " Enter answer · PgUp/Dn question · Ctrl+J newline · Ctrl+G editor",
                " Enter 回答 · PgUp/Dn 阅读问题 · Ctrl+J 换行 · Ctrl+G 编辑器",
            ),
        }
        .to_owned()
    } else if snapshot.expandable_focus.is_some() && !turn_active(snapshot) && action.is_none() {
        ui_text(
            " F6 next · F7 toggle · Esc unfocus",
            " F6 下一项 · F7 展开或折叠 · Esc 取消聚焦",
        )
        .to_owned()
    } else if snapshot.can_restore_cleared {
        ui_text(" F5 restore cleared draft", " F5 恢复已清空的草稿").to_owned()
    } else if turn_active(snapshot) {
        ui_text(
            " Enter queue · /queue · Esc · Ctrl+O",
            " Enter 排队 · /queue · Esc · Ctrl+O",
        )
        .to_owned()
    } else if !snapshot.input.is_empty() {
        ui_text(
            " Enter submit · Ctrl+J newline",
            " Enter 发送 · Ctrl+J 换行",
        )
        .to_owned()
    } else {
        ui_text(" ? shortcuts", " ? 快捷键").to_owned()
    };
    if snapshot.selection.is_some()
        && let Some(notice) = &snapshot.notice
    {
        left = format!(" {} ·{}", terminal_text(notice), left);
    }
    if snapshot.turn_edits_allowed {
        left = format!(" {} ·{}", ui_text("Edits allowed", "本轮已允许编辑"), left);
    }
    if snapshot.changes.is_none()
        && let Some(status) = snapshot.composer_draft_status
        && (status != "Composer draft saved"
            || !snapshot.input.is_empty()
            || !snapshot.attachments.is_empty())
    {
        let label = match status {
            "Composer draft saved" => ui_text(status, "草稿已保存"),
            "Composer draft pending" => ui_text(status, "草稿待保存"),
            "Composer draft unsaved" => ui_text(status, "草稿未保存"),
            "Composer draft unknown" => ui_text(status, "草稿保存结果未知"),
            _ => status,
        };
        if left.width() + 3 + label.width() <= usize::from(area.width) {
            left = format!("{left} · {label}");
        } else if !snapshot.approval_waiting
            && snapshot.decision == DecisionFrame::Ordinary
            && matches!(status, "Composer draft unsaved" | "Composer draft unknown")
        {
            left = format!(" {label}");
        }
    }
    if let Some(status) = snapshot.recovery_draft_status {
        let label = match status {
            "Recovery edit" => ui_text(status, "编辑恢复的输入"),
            "Recovery edit saved" => ui_text(status, "修改已保存"),
            "Recovery edit pending" => ui_text(status, "修改待保存"),
            "Recovery edit unsaved" => ui_text(status, "修改未保存"),
            "Recovery edit unknown" => ui_text(status, "修改保存结果未知"),
            _ => status,
        };
        left = format!("{left} · {label}");
    }
    if area.height == 2 {
        let [action_area, status_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
        frame.render_widget(Paragraph::new(left).style(style::muted()), action_area);
        frame.render_widget(
            Paragraph::new(footer_status(snapshot, usize::from(area.width))).style(style::body()),
            status_area,
        );
        return;
    }
    let status = footer_status(snapshot, usize::from(area.width));
    let left_width = UnicodeWidthStr::width(left.as_str());
    let status_width = UnicodeWidthStr::width(status.as_str());
    let action_priority = menu_open
        || matches!(snapshot.decision, DecisionFrame::Dictation(_))
        || snapshot.expandable_focus.is_some()
        || snapshot.history_search.is_some()
        || snapshot.can_restore_cleared
        || snapshot.changes.is_some()
        || snapshot.recovery_panel.is_some()
        || snapshot
            .composer_draft_status
            .is_some_and(|status| status != "Composer draft saved")
        || snapshot.approval_note_editor.is_some()
        || action.is_some()
        || turn_active(snapshot)
        || snapshot.coding_child_prompt.is_some()
        || snapshot.coding_child_response_pending;
    let line = if status_width + left_width + FOOTER_FIELD_GAP.len() <= usize::from(area.width) {
        Line::from(vec![
            Span::styled(left, style::muted()),
            Span::raw(FOOTER_FIELD_GAP),
            Span::styled(status, style::body()),
        ])
    } else if action_priority {
        Line::from(Span::styled(left, style::muted()))
    } else {
        Line::from(Span::styled(status, style::body()))
    };
    frame.render_widget(Paragraph::new(line), area);
}

fn footer_height(area: Rect, header_height: u16) -> u16 {
    u16::from(area.height > header_height)
}

fn footer_status(snapshot: &RenderSnapshot, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if let Some(TurnFailureReason::ToolFeedbackLimit { limit }) =
        snapshot.view.runtime.current_turn_failure_reason
    {
        return if chinese_ui() {
            format!("已达工具反馈上限 {limit} · 修改已保留 · 请开始新一轮")
        } else {
            format!("Limit {limit} · edits kept · new Turn")
        };
    }
    let model = snapshot.disclosure.provider.model.as_str();
    let effort = display_effort(snapshot);
    let permission = snapshot.disclosure.approval_policy;
    let goal = snapshot
        .goal_status
        .as_deref()
        .filter(|goal| *goal != "GOAL COMPLETE");
    let plan = (snapshot.disclosure.collaboration_mode == "plan").then_some("PLAN");
    let thinking = display_thinking(snapshot);
    let full = status_fields(
        model,
        [
            plan,
            goal,
            effort.as_deref(),
            thinking.as_deref(),
            Some(permission),
        ],
    );
    if UnicodeWidthStr::width(full.as_str()) <= width {
        return full;
    }

    // Drop optional settings only after shortening the model and removing thinking.
    for (keep_effort, keep_thinking) in [(true, true), (true, false), (false, false)] {
        let effort_field = if keep_effort { effort.as_deref() } else { None };
        let thinking_field = if keep_thinking {
            thinking.as_deref()
        } else {
            None
        };
        let suffix = status_fields(
            "",
            [plan, goal, effort_field, thinking_field, Some(permission)],
        );
        if UnicodeWidthStr::width(suffix.as_str()) <= width {
            return fit_model_status(model, &suffix, width).unwrap_or(suffix);
        }
    }

    let goal_and_permission = status_fields("", [goal, Some(permission)]);
    if UnicodeWidthStr::width(goal_and_permission.as_str()) <= width {
        return goal_and_permission;
    }
    let plan_and_permission = status_fields("", [plan, Some(permission)]);
    if UnicodeWidthStr::width(plan_and_permission.as_str()) <= width {
        return plan_and_permission;
    }
    changes::shorten(permission, width)
}

fn status_fields<'a>(model: &'a str, fields: impl IntoIterator<Item = Option<&'a str>>) -> String {
    let mut values = Vec::with_capacity(4);
    if !model.is_empty() {
        values.push(model);
    }
    values.extend(
        fields
            .into_iter()
            .flatten()
            .filter(|value| !value.is_empty()),
    );
    values.join(FOOTER_FIELD_GAP)
}

fn fit_model_status(model: &str, suffix: &str, width: usize) -> Option<String> {
    let suffix_width = UnicodeWidthStr::width(suffix);
    if suffix_width + FOOTER_FIELD_GAP.len() >= width {
        return None;
    }
    let model_width = width - suffix_width - FOOTER_FIELD_GAP.len();
    Some(format!(
        "{}{FOOTER_FIELD_GAP}{suffix}",
        changes::shorten(model, model_width)
    ))
}

fn display_thinking(snapshot: &RenderSnapshot) -> Option<String> {
    let kind = snapshot.disclosure.provider.kind.as_str();
    let value = match kind {
        "anthropic" => snapshot.disclosure.provider.anthropic_thinking.as_deref(),
        "gemini" => snapshot.disclosure.provider.gemini_thinking.as_deref(),
        _ => None,
    }?;
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if kind == "anthropic" {
        return Some(display_anthropic_thinking(value));
    }
    Some(
        value
            .strip_suffix(" (support unconfirmed)")
            .map_or_else(|| value.to_owned(), |value| format!("{value}?")),
    )
}

fn display_anthropic_thinking(value: &str) -> String {
    if value.starts_with("default (") {
        return "default".to_owned();
    }
    let compact = value.split("; use ").next().unwrap_or(value);
    let (setting, support) = compact
        .split_once(" (")
        .map_or((compact, None), |(setting, support)| {
            (setting, support.strip_suffix(')'))
        });
    let marker = match support {
        Some("reported supported") => "",
        Some("reported not supported") => "!",
        Some("unknown") => "?",
        _ => "",
    };
    format!("{}{marker}", changes::shorten(setting, 18))
}

fn display_effort(snapshot: &RenderSnapshot) -> Option<String> {
    match snapshot.disclosure.provider.reasoning_effort.as_deref() {
        None | Some("native default" | "native default (capability unknown)") => None,
        Some(value) if value.starts_with("configured ") => {
            let value = value
                .strip_prefix("configured ")
                .and_then(|value| value.strip_suffix(" (support unconfirmed)"))
                .unwrap_or(value);
            Some(format!("{}?", changes::shorten(value, 12)))
        }
        Some(value) => Some(changes::shorten(value, 12)),
    }
}

fn help_layout(area: Rect) -> (Rect, Rect, Rect) {
    let width = area.width.saturating_sub(2).min(72);
    let height = area.height.saturating_sub(2).min(32);
    let overlay = area.centered(Constraint::Length(width), Constraint::Length(height));
    let inner = Block::default().borders(Borders::ALL).inner(overlay);
    let [body, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
    (overlay, body, footer)
}

pub(super) fn help_scroll_bounds(area: Rect) -> (u16, u16) {
    let (_, body, _) = help_layout(area);
    let limit = help_content()
        .line_count(body.width)
        .saturating_sub(usize::from(body.height));
    (
        u16::try_from(limit).expect("fixed help text fits u16 at any terminal width"),
        body.height.max(1),
    )
}

fn help_content() -> Paragraph<'static> {
    Paragraph::new(vec![
        Line::from(Span::styled(
            ui_text("Composer", "输入与发送"),
            style::emphasis(),
        )),
        Line::from("  /help zh 中文快速上手 · /help en Quick start"),
        Line::from(ui_text("  Enter send / queue · Ctrl+J newline · Ctrl+G editor", "  Enter 发送或排队 · Ctrl+J 换行 · Ctrl+G 打开编辑器")),
        Line::from(ui_text(
            "  F9 text dictation · F9 preview · F10 keep draft · Ctrl+X restore",
            "  F9 听写文字 · 再按 F9 预览 · F10 保留草稿 · Ctrl+X 恢复原稿",
        )),
        Line::from(ui_text("  /interrupt stop this turn and all supervised tasks in this session", "  /interrupt 停止本轮和本会话所有受监督的任务")),
        Line::from(ui_text("  /resume continue a session · /changes see edits and checks", "  /resume 恢复会话 · /changes 查看变更和检查结果")),
        Line::from(ui_text("  Ctrl+N or /new start a session · Ctrl+P switch · drafts stay with each", "  Ctrl+N 或 /new 新建会话 · Ctrl+P 切换 · 各会话保留各自的草稿")),
        Line::from(ui_text("  Ctrl+Q or /exit saves drafts, stops supervised tasks and quits", "  Ctrl+Q 或 /exit 保存草稿、停止受监督的任务并退出")),
        Line::default(),
        Line::from(Span::styled(ui_text("Background tasks", "后台任务"), style::emphasis())),
        Line::from(ui_text("  /tasks inspect · ←/→ switch tasks · /tasks ID open one", "  /tasks 查看 · ←/→ 切换任务 · /tasks ID 打开指定任务")),
        Line::from(ui_text("  Process logs: s stdout/stderr · G latest · n/p page · o toggle", "  进程日志 · s 切换 stdout/stderr · G 最新 · n/p 翻页 · o 切换显示")),
        Line::from(ui_text("  Esc back · /tasks stop ID stops only that task", "  Esc 返回 · /tasks stop ID 只停止指定任务")),
        Line::from(ui_text("  /tasks wait ID [WAIT_MS] wait up to 30 seconds", "  /tasks wait ID [WAIT_MS] 最多等待 30 秒")),
        Line::default(),
        Line::from(Span::styled(ui_text("Drafts and sessions", "草稿与会话"), style::emphasis())),
        Line::from(ui_text("  Click draft text to move the cursor · Ctrl+←/→ move by word", "  单击草稿移动光标 · Ctrl+←/→ 按词移动")),
        Line::from(ui_text("  Shift+←/→ select · Ctrl+Shift+←/→ select by word", "  Shift+←/→ 选择 · Ctrl+Shift+←/→ 按词选择")),
        Line::from(ui_text("  Alt+M pin selection · move without Shift · Shift+←/→ select another", "  Alt+M 固定当前选区 · 松开 Shift 移动 · Shift+←/→ 再选一段")),
        Line::from(ui_text("  Ctrl+_ undo in draft, answer or denial note · Esc deselect", "  Ctrl+_ 撤销对草稿、回答或拒绝理由的编辑 · Esc 取消选择")),
        Line::from(ui_text("  Denial note · Enter deny · Esc deselect · Esc again to go back", "  拒绝理由中按 Enter 拒绝 · Esc 取消选择 · 再按 Esc 返回")),
        Line::from(ui_text("  Alt+Backspace deletes one part · Ctrl+W deletes back to whitespace", "  Alt+Backspace 删除一段 · Ctrl+W 向前删除至空白处")),
        Line::from(ui_text("  ↑/↓ history · Ctrl+R search · ↓ returns to your draft", "  ↑/↓ 浏览历史 · Ctrl+R 搜索 · ↓ 返回草稿")),
        Line::from(ui_text("  /config [preview|keep|new] review or apply configuration changes", "  /config [preview|keep|new] 查看或应用配置变化")),
        Line::from(ui_text("  /new keeps the currently loaded configuration", "  /new 沿用当前已加载的配置")),
        Line::from(ui_text("  Ctrl+S saves or retries the ordinary composer draft", "  Ctrl+S 保存普通输入框的草稿或重试保存")),
        Line::from(ui_text("  /fork branches history; /fork --from selects an old request; files stay shared", "  /fork 从历史分支 · /fork --from 选择旧请求 · 工作区文件仍共享")),
        Line::from(ui_text("  Esc closes suggestions · Esc or Ctrl+C without a selection clears an idle draft or interrupts work", "  Esc 关闭候选 · 无选区时，Esc 或 Ctrl+C 在空闲时清空草稿，工作中则中断")),
        Line::from(ui_text("  F5 restores the last cleared draft and attachments in an empty composer", "  输入框为空时按 F5 恢复最近清空的草稿和附件")),
        Line::from(ui_text("  PgUp/PgDn read the question · Enter sends only your answer", "  PgUp/PgDn 阅读问题 · Enter 仅发送回答")),
        Line::from(ui_text("  Ctrl+Z suspend · shell fg resumes", "  Ctrl+Z 挂起 · 在 shell 中输入 fg 恢复")),
        Line::from(ui_text("  Transcript: drag selects · Ctrl+C copies", "  对话中拖动选择 · Ctrl+C 复制")),
        Line::from(ui_text("  Expandable rows: click to expand · F6 focus · F7 expand", "  可展开的行支持单击展开 · F6 聚焦 · F7 展开或折叠")),
        Line::from(ui_text("  Draft: drag selects · Ctrl+C copies · typing or Backspace/Delete replaces selection · wheel scrolls draft", "  草稿中拖动选择 · Ctrl+C 复制 · 输入替换选区 · Backspace/Delete 删除选区 · 滚轮滚动草稿")),
        Line::from(ui_text("  / commands · /attach paths · @ files · Tab/Enter complete", "  / 查命令 · /attach 附加路径 · @ 查文件 · Tab/Enter 补全")),
        Line::from(ui_text("  ! <command> runs a local shell Turn · ask/auto Workspace · full host", "  ! <command> 运行本地命令 · ask/auto 限工作区 · full 访问主机")),
        Line::from(ui_text("  /skills browse Personal and Workspace Skills · /skill NAME TASK runs one", "  /skills 浏览个人和工作区技能 · /skill NAME TASK 运行技能")),
        Line::from(ui_text("  /template NAME [ARGUMENTS] prepares an editable Skill draft · Enter sends it", "  /template NAME [ARGUMENTS] 准备可编辑的技能草稿 · Enter 发送")),
        Line::from(ui_text("  /template --preview NAME [ARGUMENTS] shows text and tools · draft unchanged", "  /template --preview NAME [ARGUMENTS] 预览文本和工具，保留原稿")),
        Line::from(ui_text("  /coding-role NAME TASK selects instructions and model preferences for a new coding child", "  /coding-role NAME TASK 为新编程子任务选择角色指令和模型偏好")),
        Line::from(ui_text("  /mcp · /lsp · /hooks inspect configured services and checks", "  /mcp · /lsp · /hooks 查看已配置的服务和检查")),
        Line::from(ui_text("  /permissions [ask|auto|full|rules|revoke <id|all>] manage this Session's scope and exact-call rules", "  /permissions [ask|auto|full|rules|revoke <id|all>] 管理本会话权限与精确调用规则")),
        Line::from(ui_text("  /plan [on|off|status] enter Plan or return to Build without starting a Turn", "  /plan [on|off|status] 切换规划和实施模式，或查看状态，不发起新一轮")),
        Line::from(ui_text("  /plan list [BEFORE] browse numbered answers · /plan show N preview the draft", "  /plan list [BEFORE] 浏览带编号的回答 · /plan show N 预览草稿")),
        Line::from(ui_text("  /plan implement N use answer N and the discussion that followed", "  /plan implement N 使用第 N 条回答和后续讨论")),
        Line::from(ui_text("  /plan implement uses the latest answer. Both save a draft and switch to Build.", "  /plan implement 使用最新回答。两种方式都会保存草稿并切换到实施模式。")),
        Line::from(ui_text("  Review or edit the draft, then press Enter to send it", "  查看或修改草稿后，按 Enter 发送")),
        Line::from("  /goal set [--tokens N] OBJECTIVE · /goal pause|resume|clear · /goal budget N|none"),
        Line::from(ui_text("  /goal status shows provider-reported token usage and unknown requests; footer shows Goal state", "  /goal status 查看服务报告的 token 用量及用量未知的请求，底栏显示目标状态")),
        Line::from(ui_text("  The budget gates later Provider sends; in-flight requests may exceed it", "  预算限制后续模型请求。进行中的请求可能超出预算，")),
        Line::from(ui_text("  and previously authorized Tools can finish", "  已授权的工具仍可执行完毕。")),
        Line::from(ui_text("  /checkpoint save the current stable Session boundary", "  /checkpoint 保存当前稳定状态的检查点")),
        Line::from(ui_text("  /rewind [--to CHECKPOINT] preview; /rewind --apply applies reviewed target", "  /rewind [--to CHECKPOINT] 预览 · /rewind --apply 执行已核对的回退")),
        Line::from("  /review [--workspace ID] [--staged|--uncommitted|--base REF|--commit REF] [--path PATH] [focus]"),
        Line::from("  /review --branch HEAD (--base BASE|--merge-base BASE) [--path PATH] [focus]"),
        Line::from(ui_text("  /review --status CHILD_ID checks a saved branch review's current refs locally", "  /review --status CHILD_ID 在本地核对已保存分支审查的当前引用")),
        Line::from(ui_text("  Focus a branch review with F6; F8 checks its status when idle", "  F6 聚焦分支审查 · 空闲时按 F8 查看状态")),
        Line::from(ui_text("  /review --continue CHILD_ID FOCUS continues a commit or branch review", "  /review --continue CHILD_ID FOCUS 继续审查提交或分支")),
        Line::from(ui_text("  Continuation keeps the original workspace, path selection, and comparison", "  续审沿用原工作区、路径范围和比较方式")),
        Line::from(ui_text("  For large --uncommitted reviews, use the displayed --continue command for missing and changed ranges", "  大型 --uncommitted 审查按提示用 --continue 补查遗漏和变化的范围")),
        Line::from(ui_text("  /review --recheck CHILD_ID [FOCUS] rechecks fixes in a local review", "  /review --recheck CHILD_ID [FOCUS] 复查本地审查发现的问题")),
        Line::from(ui_text("  Uses the original paths and current worktree or index; base stays pinned", "  复查保留原路径和基准，读取当前工作树或暂存区")),
        Line::from(ui_text("  The child keeps earlier findings and records newly read evidence", "  子会话保留原发现，记录新读到的证据")),
        Line::from(ui_text("  Staged: Workspace reads are context; findings use the index diff", "  审查暂存内容时，工作区读取只供参考，结论以暂存区差异为准")),
        Line::from(ui_text("  Expand the review result to select and copy its child ID", "  展开审查结果可选择和复制子会话 ID")),
        Line::from(
            ui_text("  /effort [LEVEL|default] choose connected native effort or inspect its status", "  /effort [LEVEL|default] 设置模型推理强度或查看状态"),
        ),
        Line::from(
            ui_text("  /thinking [default|adaptive|enabled N|level EXACT|budget INTEGER] choose native thinking or inspect its status", "  /thinking [default|adaptive|enabled N|level EXACT|budget INTEGER] 设置模型的思考方式或查看状态"),
        ),
        Line::from(
            ui_text("  /language chooses a reply language by code or name · zh / 中文", "  /language zh 或 /language 中文 只设置模型回复语言，界面语言不变"),
        ),
        Line::from(ui_text("  /steer TEXT adds text guidance to the active Turn", "  /steer TEXT 为本轮补充文字指引")),
        Line::from("  /queue [show ID|recall [ID]|delete ID|first ID|send|clear]"),
        Line::from(ui_text("  /retry confirms an uncertain input reservation · /draft cancel cancels it", "  /retry 确认结果不明的输入预留 · /draft cancel 取消预留")),
        Line::from(ui_text("  F4 or /draft lists recovered inputs · /draft show ID shows details", "  F4 或 /draft 列出恢复的输入 · /draft show ID 查看详情")),
        Line::from(ui_text("  F3 shows the complete notice", "  F3 查看完整通知")),
        Line::default(),
        Line::from(Span::styled(
            ui_text("Conversation", "对话记录"),
            style::emphasis(),
        )),
        Line::from(ui_text("  PgUp/PgDn scroll · End latest · Ctrl+F search conversation", "  PgUp/PgDn 滚动 · End 回到最新 · Ctrl+F 搜索对话")),
        Line::from(ui_text("  Set CODEPURSUIT_REDUCED_MOTION=1 at startup to skip response previews", "  启动时设置 CODEPURSUIT_REDUCED_MOTION=1 可关闭回复预览")),
        Line::from(ui_text("  Search: ↑↓ matches · Enter read original text · n/N next/previous · Esc back", "  搜索时 ↑↓ 选结果 · Enter 读原文 · n/N 下一个或上一个 · Esc 返回")),
        Line::from(ui_text("  Reading: Shift+arrows or Shift+PgUp/PgDn select across pages · Ctrl+C requests a copy", "  阅读时按 Shift+方向键或 Shift+PgUp/PgDn 跨页选择 · Ctrl+C 请求复制")),
        Line::from(ui_text("  Drag transcript to select · release keeps it · Ctrl+C copies selection", "  拖动选择对话内容，松开保留选区 · Ctrl+C 复制选区")),
        Line::from(ui_text("  /copy copies the latest complete agent response", "  /copy 复制最近一次完整回复")),
        Line::from(ui_text("  /partial lists unfinished output · /partial show ATTEMPT ITEM [OFFSET] reads a page", "  /partial 列出未完成输出 · /partial show ATTEMPT ITEM [OFFSET] 分页阅读")),
        Line::from(ui_text("  /partial continue ATTEMPT [instruction] starts a new request using that source", "  /partial continue ATTEMPT [instruction] 用选定的输出发起新请求")),
        Line::from(ui_text("  Ctrl+click source link · /open path:line · e editor · v viewer · Esc back", "  Ctrl+单击源码链接 · /open path:line · e 编辑器 · v 查看器 · Esc 返回")),
        Line::from(ui_text("  Ctrl+O activity / Session inspector", "  Ctrl+O 查看活动和会话详情")),
        Line::from(ui_text("  Ctrl+T expand / collapse activity groups (all original rows)", "  Ctrl+T 展开或折叠活动组，展开可见所有原始行")),
        Line::from(ui_text("  [ / ] previous or next activity · Esc return", "  [ / ] 上一个或下一个活动 · Esc 返回")),
        Line::from(ui_text("  /changes [--staged|--base <ref>] browse Workspace edits", "  /changes [--staged|--base <ref>] 浏览工作区变更")),
        Line::from(ui_text("  /changes --check-files [ATTEMPT_ID EFFECT_ID|--list|--result] compare verification files", "  /changes --check-files [ATTEMPT_ID EFFECT_ID|--list|--result] 比较验证涉及的文件")),
        Line::from(ui_text("  Changes: / filter paths · Enter browse · Esc clear / close", "  变更页按 / 筛选路径 · Enter 浏览 · Esc 清空或关闭")),
        Line::from(ui_text("  ↑↓ select · PgUp/PgDn diff · w worktree · s staged · r refresh", "  ↑↓ 选择 · PgUp/PgDn 查看差异 · w 工作树 · s 暂存区 · r 刷新")),
        Line::from(ui_text("  m Git / managed history · v verification history · Esc back", "  m 切换 Git 和受管历史 · v 验证历史 · Esc 返回")),
        Line::default(),
        Line::from(ui_text("  Permission: ask prompts · auto reviews eligible Host/web requests · full permits authorized intents; default processes use Guarded Host", "  权限模式 · ask 按需询问 · auto 自动审核符合条件的主机或网络请求 · full 允许已授权操作，默认使用 Guarded Host 运行进程")),
        Line::default(),
        Line::from(Span::styled(
            ui_text("Actions", "审批"),
            style::emphasis(),
        )),
        Line::from(ui_text("  F2 review · Esc back to draft", "  F2 查看审批 · Esc 返回草稿")),
        Line::from(ui_text("  Y/Enter once · N deny · R deny with note", "  Y/Enter 仅允许一次 · N 拒绝 · R 拒绝并说明理由")),
        Line::from(ui_text("  A edits for this request", "  A 允许本次请求的受管编辑 · P 本次打开期间允许重复相同调用")),
    ])
    .style(style::body())
    .wrap(Wrap { trim: false })
}

fn render_help(frame: &mut Frame<'_>, area: Rect, scroll: u16) {
    let (overlay, body, footer) = help_layout(area);
    let (limit, _) = help_scroll_bounds(area);
    let scroll = scroll.min(limit);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Block::default()
            .title(ui_text(" CodePursuit shortcuts ", " CodePursuit 快捷键 "))
            .borders(Borders::ALL)
            .border_style(style::focus()),
        overlay,
    );
    frame.render_widget(help_content().scroll((scroll, 0)), body);
    if !body.is_empty() {
        frame.set_cursor_position((body.x, body.y));
    }
    frame.render_widget(
        Paragraph::new(format!(
            " {scroll}/{limit} · ↑↓/Pg · Esc {}",
            ui_text("back", "返回")
        ))
        .style(style::muted()),
        footer,
    );
}

fn render_service_status(frame: &mut Frame<'_>, area: Rect, snapshot: &RenderSnapshot) {
    let width = area.width.saturating_sub(2).min(104);
    let height = area.height.saturating_sub(2).min(24);
    if width < 12 || height < 5 {
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(ui_text(
                "Tool services: enlarge terminal · Esc close",
                "工具服务 · 请放大终端 · Esc 关闭",
            )),
            area,
        );
        return;
    }
    let overlay = area.centered(Constraint::Length(width), Constraint::Length(height));
    frame.render_widget(Clear, overlay);
    let title = match snapshot.service_status_title.as_deref() {
        Some("Notice") => ui_text("Notice", "通知"),
        Some("Recovered input") => ui_text("Recovered input", "恢复的输入"),
        Some("Configuration preview") => ui_text("Configuration preview", "配置预览"),
        Some("Queued inputs") => ui_text("Queued inputs", "排队消息"),
        Some("Queued input") => ui_text("Queued input", "排队消息详情"),
        Some("Template preview") => ui_text("Template preview", "模板预览"),
        Some("Unfinished provider output") => {
            ui_text("Unfinished provider output", "未完成的模型输出")
        }
        Some("Observed provider text") => ui_text("Observed provider text", "已收到的模型文本"),
        Some("Session Goal") => ui_text("Session Goal", "会话目标"),
        Some("Session permission rules") => ui_text("Session permission rules", "会话权限规则"),
        Some("Branch review status") => ui_text("Branch review status", "分支审查状态"),
        Some("MCP servers") => ui_text("MCP servers", "MCP 服务"),
        Some("Configured Hooks") => ui_text("Configured Hooks", "已配置的钩子"),
        Some("Language servers") => ui_text("Language servers", "语言服务"),
        Some(title) => title,
        None => ui_text("Tool services", "工具服务"),
    };
    let block = Block::default()
        .title(format!(" {title} "))
        .borders(Borders::ALL)
        .border_style(style::focus());
    let inner = block.inner(overlay);
    frame.render_widget(block, overlay);
    let [content, footer] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
    let status = snapshot
        .service_status
        .as_deref()
        .expect("Service overlay has a status catalog");
    let lines = status
        .iter()
        .map(|line| Line::from(terminal_text(line).into_owned()))
        .collect::<Vec<_>>();
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let scroll = if snapshot.service_status_scroll == 0 {
        0
    } else {
        let limit = paragraph
            .line_count(content.width)
            .saturating_sub(usize::from(content.height));
        usize::from(snapshot.service_status_scroll).min(limit) as u16
    };
    frame.render_widget(paragraph.scroll((scroll, 0)), content);
    if !content.is_empty() {
        frame.set_cursor_position((content.x, content.y));
    }
    frame.render_widget(
        Paragraph::new(match snapshot.service_status_title.as_deref() {
            Some("Recovered input") if footer.width < 45 => {
                ui_text("Esc close · y copy · ↑↓/Pg", "Esc 关闭 · y 复制 · ↑↓/Pg")
            }
            Some("Configuration preview") if footer.width < 49 => ui_text(
                "Esc · K keep · N new Session · ↑↓/Pg",
                "Esc · K 保留 · N 新会话 · ↑↓/Pg",
            ),
            Some("Recovered input") => ui_text(
                "↑↓/PgUp/PgDn scroll · y copy text · Esc close",
                "↑↓/PgUp/PgDn 滚动 · y 复制文本 · Esc 关闭",
            ),
            Some("Configuration preview") => ui_text(
                "↑↓/Pg scroll · K keep · N new Session · Esc close",
                "↑↓/Pg 滚动 · K 保留 · N 新会话 · Esc 关闭",
            ),
            _ if footer.width < 42 => ui_text(
                "Esc close · ↑↓/Pg · Home/End",
                "Esc 关闭 · ↑↓/Pg · Home/End",
            ),
            _ => ui_text(
                "↑↓/PgUp/PgDn scroll · Home/End · Esc close",
                "↑↓/PgUp/PgDn 滚动 · Home/End · Esc 关闭",
            ),
        })
        .style(style::muted()),
        footer,
    );
}

fn render_rewind_preview(frame: &mut Frame<'_>, area: Rect, snapshot: &RewindPreviewSnapshot) {
    let width = area.width.saturating_sub(2).min(112);
    let height = area.height.saturating_sub(2).min(28);
    if width < 18 || height < 5 {
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(ui_text(
                "Rewind preview: enlarge terminal · Esc close",
                "回退预览 · 请放大终端 · Esc 关闭",
            )),
            area,
        );
        return;
    }
    let overlay = area.centered(Constraint::Length(width), Constraint::Length(height));
    frame.render_widget(Clear, overlay);
    let block = Block::default()
        .title(ui_text(" Rewind preview · dry-run ", " 回退预览 · 未执行 "))
        .borders(Borders::ALL)
        .border_style(style::warning());
    let inner = block.inner(overlay);
    frame.render_widget(block, overlay);
    let footer = rewind_preview_footer(&snapshot.plan, inner.width);
    let footer_height = rewind_preview_footer_height(&footer, inner.width, inner.height);
    let [content, footer_area] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(footer_height)]).areas(inner);
    let lines = snapshot
        .plan
        .display_lines()
        .into_iter()
        .map(|line| Line::from(terminal_text(&line).into_owned()))
        .collect::<Vec<_>>();
    let max_scroll = rewind_preview_scroll_limit(area, &snapshot.plan);
    let scroll = snapshot.scroll.min(max_scroll);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        content,
    );
    frame.render_widget(
        Paragraph::new(footer)
            .style(style::muted())
            .wrap(Wrap { trim: false }),
        footer_area,
    );
}

fn rewind_preview_footer(plan: &crate::RewindPlan, inner_width: u16) -> String {
    if inner_width < 18 {
        if plan.can_apply() {
            "/rewind --apply\nEsc · ↑↓".to_owned()
        } else {
            ui_text("blocked\nEsc · ↑↓", "无法回退\nEsc · ↑↓").to_owned()
        }
    } else if inner_width < 64 {
        if plan.can_apply() {
            ui_text(
                "↑↓ scroll · /rewind --apply · Esc",
                "↑↓ 滚动 · /rewind --apply · Esc",
            )
            .to_owned()
        } else {
            ui_text("↑↓ scroll · blocked · Esc", "↑↓ 滚动 · 无法回退 · Esc").to_owned()
        }
    } else if plan.can_apply() {
        ui_text(
            "↑↓/PgUp/PgDn scroll · /rewind --apply · Enter does not apply · Esc close",
            "↑↓/PgUp/PgDn 滚动 · /rewind --apply 执行 · Enter 不执行 · Esc 关闭",
        )
        .to_owned()
    } else {
        ui_text(
            "↑↓/PgUp/PgDn scroll · blocked · Esc close",
            "↑↓/PgUp/PgDn 滚动 · 无法回退 · Esc 关闭",
        )
        .to_owned()
    }
}

fn rewind_preview_footer_height(footer: &str, inner_width: u16, inner_height: u16) -> u16 {
    Paragraph::new(footer.to_owned())
        .wrap(Wrap { trim: false })
        .line_count(inner_width)
        .clamp(1, usize::from(inner_height.saturating_sub(1))) as u16
}

pub(super) fn rewind_preview_scroll_limit(area: Rect, plan: &crate::RewindPlan) -> u16 {
    let width = area.width.saturating_sub(2).min(112);
    let height = area.height.saturating_sub(2).min(28);
    if width < 18 || height < 5 {
        return 0;
    }
    let content_width = width.saturating_sub(2);
    let inner_height = height.saturating_sub(2);
    let footer = rewind_preview_footer(plan, content_width);
    let footer_height = rewind_preview_footer_height(&footer, content_width, inner_height);
    let content_height = inner_height.saturating_sub(footer_height);
    let total_height = plan
        .display_lines()
        .iter()
        .map(|line| {
            Paragraph::new(Line::from(terminal_text(line).into_owned()))
                .wrap(Wrap { trim: false })
                .line_count(content_width)
        })
        .sum::<usize>();
    total_height
        .saturating_sub(usize::from(content_height))
        .min(u16::MAX as usize) as u16
}

pub(super) fn service_status_scroll_limit(area: Rect, lines: &[String]) -> u16 {
    let width = area.width.saturating_sub(2).min(104);
    let height = area.height.saturating_sub(2).min(24);
    if width < 12 || height < 5 {
        return 0;
    }
    let content_width = width.saturating_sub(2);
    let content_height = height.saturating_sub(3);
    let total_height = lines
        .iter()
        .map(|line| {
            Paragraph::new(Line::from(terminal_text(line).into_owned()))
                .wrap(Wrap { trim: false })
                .line_count(content_width)
        })
        .sum::<usize>();
    total_height
        .saturating_sub(usize::from(content_height))
        .min(u16::MAX as usize) as u16
}

fn render_skills(frame: &mut Frame<'_>, area: Rect, snapshot: &super::skills::SkillsSnapshot) {
    let width = area.width.saturating_sub(2).min(104);
    let height = area.height.saturating_sub(2).min(24);
    if width < 12 || height < 5 {
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new("Skills: enlarge terminal · Esc cancel"),
            area,
        );
        return;
    }
    let overlay = area.centered(Constraint::Length(width), Constraint::Length(height));
    frame.render_widget(Clear, overlay);
    let issue_count = snapshot.issues.len() + snapshot.shadowed_names.len();
    let status = match (issue_count, snapshot.truncated) {
        (0, false) => String::new(),
        (0, true) => " · limited".to_owned(),
        (count, false) => format!(" · {count} issue(s)"),
        (count, true) => format!(" · {count} issue(s) · limited"),
    };
    let block = Block::default()
        .title(format!(" Skills · {}{status} ", snapshot.policy))
        .borders(Borders::ALL)
        .border_style(style::focus());
    let inner = block.inner(overlay);
    frame.render_widget(block, overlay);
    let desired_preview_height = 8u16
        .saturating_add(snapshot.issues.len().min(2) as u16)
        .saturating_add(snapshot.shadowed_names.len().min(2) as u16)
        .saturating_add(u16::from(snapshot.truncated));
    let footer_height = 1u16;
    let minimum_list_height = 1u16;
    let available_middle = inner.height.saturating_sub(1 + footer_height);
    let preview_height = if available_middle >= minimum_list_height + 3 {
        desired_preview_height.min(available_middle.saturating_sub(minimum_list_height))
    } else {
        0
    };
    let list_height = available_middle.saturating_sub(preview_height);
    let [search, list, preview, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(list_height),
        Constraint::Length(preview_height),
        Constraint::Length(footer_height),
    ])
    .areas(inner);

    let query = if snapshot.query.is_empty() {
        ui_text("type to filter", "输入关键词筛选").to_owned()
    } else {
        snapshot.query.clone()
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(ui_text(" Filter: ", " 筛选 "), style::muted()),
            Span::styled(terminal_text(&query).into_owned(), style::body()),
        ])),
        search,
    );
    let query_width = Line::from(terminal_text(&snapshot.query).into_owned()).width();
    frame.set_cursor_position((
        search.x + (9 + query_width).min(usize::from(search.width - 1)) as u16,
        search.y,
    ));

    let capacity = list.height as usize;
    let selected = snapshot
        .selected
        .min(snapshot.skills.len().saturating_sub(1));
    let start = selected.saturating_sub(capacity.saturating_sub(1));
    let lines = if snapshot.skills.is_empty() {
        vec![Line::from(Span::styled(
            "  No matching Skills.",
            style::muted(),
        ))]
    } else {
        snapshot
            .skills
            .iter()
            .enumerate()
            .skip(start)
            .take(capacity)
            .map(|(index, skill)| {
                let style = if index == selected {
                    style::selected().add_modifier(Modifier::BOLD)
                } else {
                    style::body()
                };
                Line::from(vec![
                    Span::styled(
                        format!(
                            "{}{:<20} ",
                            if index == selected { ">" } else { " " },
                            terminal_text(&skill.name)
                        ),
                        style,
                    ),
                    Span::styled(
                        format!("[{}] ", crate::skills::skill_source_label(&skill.source)),
                        style,
                    ),
                    Span::styled(
                        if skill.automatic_enabled {
                            "[auto] "
                        } else {
                            "[manual] "
                        },
                        style,
                    ),
                    Span::styled(terminal_text(&skill.description).into_owned(), style),
                ])
                .style(style)
            })
            .collect()
    };
    frame.render_widget(Paragraph::new(lines), list);

    let mut preview_lines = Vec::new();
    if let Some(skill) = snapshot.skills.get(selected) {
        preview_lines.push(Line::from(vec![
            Span::styled("Source: ", style::muted()),
            Span::styled(
                format!(
                    "{}{} · {}",
                    crate::skills::skill_source_label(&skill.source),
                    if skill.shadows_personal {
                        " (overrides Personal)"
                    } else {
                        ""
                    },
                    terminal_text(&skill.local_path),
                ),
                style::warning(),
            ),
        ]));
        preview_lines.push(Line::from(vec![
            Span::styled("Automatic: ", style::muted()),
            Span::styled(
                if skill.disable_model_invocation {
                    crate::skills::manual_only_status(
                        &snapshot.policy,
                        &skill.source,
                        skill.invocation_note.as_deref(),
                    )
                } else if skill.automatic_enabled {
                    "enabled under the current policy".to_owned()
                } else {
                    "off under the current policy; explicit use is available".to_owned()
                },
                if skill.automatic_enabled {
                    style::success()
                } else {
                    style::warning()
                },
            ),
        ]));
        if let Some(coding) = &skill.coding {
            preview_lines.push(Line::from(vec![
                Span::styled("Coding role: ", style::muted()),
                Span::styled(crate::skills::coding_role_label(coding), style::body()),
            ]));
            preview_lines.push(Line::from(Span::styled(
                format!("Use /coding-role {} TASK", terminal_text(&skill.name)),
                style::body(),
            )));
        }
        preview_lines.push(Line::from(vec![
            Span::styled("Relative path: ", style::muted()),
            Span::styled(terminal_text(&skill.path).into_owned(), style::body()),
        ]));
    } else {
        preview_lines.push(Line::from(Span::styled(
            "Select a Skill to preview its source and automatic availability.",
            style::muted(),
        )));
    }
    if snapshot.truncated {
        preview_lines.push(Line::from(Span::styled(
            "Catalog truncated; only the bounded listing is shown.",
            style::warning(),
        )));
    }
    for issue in snapshot.issues.iter().take(2) {
        preview_lines.push(Line::from(vec![
            Span::styled("Issue: ", style::error()),
            Span::styled(terminal_text(issue).into_owned(), style::error()),
        ]));
    }
    for name in snapshot.shadowed_names.iter().take(2) {
        preview_lines.push(Line::from(vec![
            Span::styled(
                "Invalid Workspace Skill (same-name fallback blocked): ",
                style::error(),
            ),
            Span::styled(terminal_text(name).into_owned(), style::error()),
        ]));
    }
    if let Some(skill) = snapshot.skills.get(selected) {
        preview_lines.push(Line::from(Span::styled(
            terminal_text(&skill.description).into_owned(),
            style::body(),
        )));
    }
    frame.render_widget(
        Paragraph::new(preview_lines)
            .block(
                Block::default()
                    .borders(Borders::TOP)
                    .border_style(style::muted()),
            )
            .wrap(Wrap { trim: true }),
        preview,
    );
    frame.render_widget(
        Paragraph::new(if footer.width < 55 {
            "↑↓ · F3 preview · Enter insert · Esc"
        } else {
            "↑↓ move · F3 preview · Enter insert /skill · Esc cancel"
        })
        .style(style::muted())
        .wrap(Wrap { trim: false }),
        footer,
    );
}

fn composer_height(input: &str, terminal_width: u16) -> u16 {
    let rows = InputRows::new(input, terminal_width.saturating_sub(4));
    (rows.len() + 2).min(MAX_COMPOSER_HEIGHT as usize) as u16
}

fn composer_height_with_attachments(snapshot: &RenderSnapshot, terminal_width: u16) -> u16 {
    composer_height(snapshot.input.as_str(), terminal_width)
        .saturating_add(composer_prefix_rows(snapshot) as u16)
        .min(MAX_COMPOSER_HEIGHT)
}

fn anthropic_messages_session(snapshot: &RenderSnapshot) -> bool {
    snapshot.disclosure.provider.kind == "anthropic"
        && snapshot.disclosure.provider.api_surface == "messages"
}

fn composer_prefix_rows(snapshot: &RenderSnapshot) -> usize {
    if snapshot.attachments.is_empty() {
        0
    } else {
        1 + usize::from(anthropic_messages_session(snapshot))
    }
}

fn phase(snapshot: &RenderSnapshot) -> (&'static str, Style) {
    if snapshot.coding_child_response_pending {
        return (ui_text("Waiting for child", "等待子任务"), style::body());
    }
    if snapshot.coding_child_prompt.is_some() {
        return (ui_text("Child approval", "子任务待审批"), style::focus());
    }
    if snapshot.problem.as_ref().is_some_and(|problem| {
        problem.cause_class == crate::interface::InterfaceCauseClass::Recovery
    }) {
        return (ui_text("Recovery required", "需要恢复"), style::error());
    }
    let Some(turn) = snapshot.view.runtime.turn.as_ref() else {
        return ("Ready", style::success());
    };
    if snapshot.view.runtime.current_turn_failure_reason.is_some() {
        return (
            ui_text("Tool feedback limit", "已达工具反馈上限"),
            style::error(),
        );
    }
    if snapshot
        .view
        .permission_review
        .as_ref()
        .is_some_and(|review| review.status == crate::PermissionReviewStatusView::Pending)
    {
        return (ui_text("Automatic review", "自动审核中"), style::focus());
    }
    if !turn.pending_approvals.is_empty() {
        return (ui_text("Waiting for approval", "等待审批"), style::focus());
    }
    if turn.pending_interaction.is_some() {
        return (ui_text("Waiting for input", "等待输入"), style::focus());
    }
    if turn.state == SnapshotTurnState::Interrupting {
        return (ui_text("Interrupting", "正在中断"), style::error());
    }
    if snapshot.view.last_context.as_ref().is_some_and(|context| {
        context.active && context.kind == crate::ContextDispatchKindView::Compaction
    }) {
        return (ui_text("Compacting", "正在压缩上下文"), style::warning());
    }
    if let Some(attempt) = snapshot.view.current_attempt.as_ref()
        && super::tool_execution_active(snapshot.view.as_ref(), &attempt.attempt_id)
    {
        return (ui_text("Running tool", "正在运行工具"), style::warning());
    }
    if turn_active(snapshot)
        && let Some(activity) = snapshot.provider_activity.as_ref()
    {
        return match activity.stage {
            super::ProviderActivityStage::WaitingForResponse => (
                ui_text("Waiting for response", "等待回复"),
                style::warning(),
            ),
            super::ProviderActivityStage::ReceivingResponse => (
                ui_text("Receiving response", "正在接收回复"),
                style::warning(),
            ),
            super::ProviderActivityStage::Responding => {
                (ui_text("Responding", "正在回复"), style::warning())
            }
        };
    }
    match turn.state {
        SnapshotTurnState::Active => (ui_text("Working", "处理中"), style::warning()),
        SnapshotTurnState::Interrupting => (ui_text("Interrupting", "正在中断"), style::error()),
        SnapshotTurnState::Committing => (ui_text("Finishing", "正在收尾"), style::warning()),
        SnapshotTurnState::Committed => ("Ready", style::success()),
        SnapshotTurnState::Interrupted if completed_local_rewind(snapshot) => {
            ("Ready", style::success())
        }
        SnapshotTurnState::Interrupted => (ui_text("Interrupted", "已中断"), style::muted()),
        SnapshotTurnState::Failed => (ui_text("Failed", "失败"), style::error()),
        SnapshotTurnState::RecoveryRequired => {
            (ui_text("Recovery required", "需要恢复"), style::error())
        }
    }
}

fn completed_local_rewind(snapshot: &RenderSnapshot) -> bool {
    snapshot
        .view
        .current_attempt
        .as_ref()
        .is_some_and(|attempt| {
            attempt.attempt_id == crate::rewind::rewind_attempt_id(&snapshot.view.session_id)
                && attempt.outcome == Some(crate::view::ModelAttemptOutcomeView::Completed)
        })
}

fn turn_active(snapshot: &RenderSnapshot) -> bool {
    view_active(&snapshot.view)
}

pub(super) fn view_active(view: &ProductView) -> bool {
    view.last_context
        .as_ref()
        .is_some_and(|context| context.active)
        || view.runtime.turn.as_ref().is_some_and(|turn| {
            matches!(
                turn.state,
                SnapshotTurnState::Active
                    | SnapshotTurnState::Interrupting
                    | SnapshotTurnState::Committing
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChangeListing, ChangeScope, RecordedVerification};
    use codepursuit_core::{InputAttachmentLineRange, InputAttachmentPath};
    use ratatui::buffer::{Buffer, Cell};
    use ratatui::style::Color;

    #[test]
    fn production_renderer_no_color_preserves_selection_in_crossterm_output() {
        const TEST: &str = "tui::render::tests::production_renderer_no_color_preserves_selection_in_crossterm_output";
        const CHILD: &str = "CODEPURSUIT_TEST_NO_COLOR_RENDER_CHILD";
        const COMPLETED: &str = "no-color-render-checked";
        if std::env::var(CHILD).as_deref() != Ok("1") {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([TEST, "--exact", "--nocapture"])
                .env(CHILD, "1")
                .env("NO_COLOR", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains(COMPLETED),
                "NO_COLOR child failed: status={}\nstdout={}\nstderr={}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        fn cells_containing<'a>(buffer: &'a Buffer, text: &str) -> &'a [Cell] {
            let expected = text.chars().map(|ch| ch.to_string()).collect::<Vec<_>>();
            for row in buffer.content().chunks(usize::from(buffer.area.width)) {
                if let Some(start) = row.windows(expected.len()).position(|cells| {
                    cells
                        .iter()
                        .map(Cell::symbol)
                        .eq(expected.iter().map(String::as_str))
                }) {
                    return &row[start..start + expected.len()];
                }
            }
            panic!("missing visible text {text:?}");
        }

        fn selection_sgr_at(output: &[u8], marker: &str) -> (bool, bool) {
            let marker = marker.as_bytes();
            let position = output
                .windows(marker.len())
                .position(|window| window == marker)
                .expect("selected menu text was not written by Crossterm");
            let (mut bold, mut reversed, mut index) = (false, false, 0);
            while index < position {
                if output[index..].starts_with(b"\x1b[") {
                    let start = index + 2;
                    let end = start
                        + output[start..position]
                            .iter()
                            .position(|byte| (0x40..=0x7e).contains(byte))
                            .expect("incomplete terminal control sequence");
                    if output[end] == b'm' {
                        let parameters = std::str::from_utf8(&output[start..end]).unwrap();
                        for parameter in parameters.split(';') {
                            match parameter {
                                "" | "0" => (bold, reversed) = (false, false),
                                "1" => bold = true,
                                "22" => bold = false,
                                "7" => reversed = true,
                                "27" => reversed = false,
                                _ => {}
                            }
                        }
                    }
                    index = end + 1;
                } else {
                    index += 1;
                }
            }
            (bold, reversed)
        }

        let mut adapter = crate::tui::tests::adapter(&[]);
        Arc::make_mut(&mut adapter.view)
            .items
            .push(crate::ProductViewItem {
                ledger_index: 0,
                updated_at: 0,
                content: crate::ProductViewContent::Assistant {
                    turn_id: codepursuit_protocol::TurnId::new("no-color-turn").unwrap(),
                    attempt_id: codepursuit_protocol::ModelAttemptId::new("no-color-attempt")
                        .unwrap(),
                    assistant_item_id: codepursuit_protocol::AssistantItemId::new("no-color-item")
                        .unwrap(),
                    text: "```rust\nfn main() { let syntax_probe = 42; }\n```".to_owned(),
                },
            });
        adapter.input = Arc::new("/".to_owned());
        adapter.input_cursor = 1;
        let mut snapshot = adapter.render_snapshot();

        let mut raw_terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        raw_terminal
            .draw(|frame| Renderer::default().render_inner(frame, &snapshot))
            .unwrap();
        let syntax = "fn main() { let syntax_probe = 42; }";
        assert!(
            cells_containing(raw_terminal.backend().buffer(), syntax)
                .iter()
                .any(|cell| cell.fg != Color::Reset),
            "the snapshot must exercise colored syntax highlighting"
        );

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        let mut renderer = Renderer::default();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let first = terminal.backend().buffer().clone();
        snapshot.command_selection = 1;
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let second = terminal.backend().buffer().clone();

        for (buffer, selected) in [(&first, "> /help"), (&second, "> /new")] {
            assert!(
                buffer
                    .content()
                    .iter()
                    .all(|cell| { cell.fg == Color::Reset && cell.bg == Color::Reset })
            );
            cells_containing(buffer, syntax);
            assert!(
                cells_containing(buffer, selected)[0]
                    .modifier
                    .contains(Modifier::BOLD | Modifier::REVERSED)
            );
        }

        use ratatui::backend::{Backend, CrosstermBackend};
        let empty = Buffer::empty(first.area);
        let mut raw_output = Vec::new();
        {
            let mut backend = CrosstermBackend::new(&mut raw_output);
            backend
                .draw(empty.diff_iter(raw_terminal.backend().buffer()))
                .unwrap();
        }
        assert_ne!(selection_sgr_at(&raw_output, "> /help"), (true, true));

        let mut output = Vec::new();
        {
            let mut backend = CrosstermBackend::new(&mut output);
            backend.draw(empty.diff_iter(&first)).unwrap();
            backend.draw(first.diff_iter(&second)).unwrap();
        }
        assert_eq!(selection_sgr_at(&output, "> /help"), (true, true));
        assert_eq!(selection_sgr_at(&output, "> /new"), (true, true));
        println!("{COMPLETED}");
    }

    #[test]
    fn wide_source_and_changes_use_terminal_width_while_conversation_stays_centered() {
        let mut adapter = crate::tui::tests::adapter(&[]);
        adapter.input = Arc::new("conversation marker".to_owned());
        adapter.input_cursor = adapter.input.len();
        let base = adapter.render_snapshot();

        for width in [132, 200] {
            let terminal_area = Rect::new(0, 0, width, 24);
            let conversation = conversation_area(terminal_area);
            let render = |snapshot: &RenderSnapshot| {
                let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(
                    width,
                    terminal_area.height,
                ))
                .unwrap();
                terminal
                    .draw(|frame| Renderer::default().render(frame, snapshot))
                    .unwrap();
                terminal.backend().buffer().clone()
            };
            let beyond_conversation = |buffer: &ratatui::buffer::Buffer| {
                buffer.content().chunks(usize::from(width)).any(|row| {
                    row[usize::from(conversation.right())..]
                        .iter()
                        .map(|cell| cell.symbol())
                        .collect::<String>()
                        .contains("TAIL")
                })
            };

            let conversation_buffer = render(&base);
            assert_eq!(conversation.width, 120);
            assert!(
                conversation_buffer
                    .content()
                    .chunks(usize::from(width))
                    .all(|row| {
                        row[..usize::from(conversation.x)]
                            .iter()
                            .chain(&row[usize::from(conversation.right())..])
                            .all(|cell| cell.symbol() == " ")
                    })
            );

            let mut source = base.clone();
            source.source = Some(crate::tui::source::SourcePanel::attachment(
                InputAttachmentPath::new("sample.rs").unwrap(),
                InputAttachmentLineRange::new(1, 1).unwrap(),
                format!("{}TAIL", "x".repeat(usize::from(width - 13))).into_bytes(),
            ));
            assert!(
                beyond_conversation(&render(&source)),
                "source width={width}"
            );

            let mut changes = base.clone();
            changes.changes = Some(ChangesSnapshot {
                workspace_id: codepursuit_protocol::WorkspaceId::new("wide-render").unwrap(),
                scope: ChangeScope::Worktree,
                managed_mode: false,
                listing: None,
                query: String::new(),
                filter_editing: false,
                matching_files: Arc::new(Vec::new()),
                selected: 0,
                list_scroll: 0,
                patch: Some(Arc::new(crate::ChangePatch {
                    text: format!("+{}TAIL\n", "x".repeat(usize::from(width - 39))),
                    omitted_bytes: 0,
                })),
                patch_scroll: 0,
                loading: false,
                error: None,
                verifications: Arc::new(Vec::new()),
            });
            assert!(
                beyond_conversation(&render(&changes)),
                "changes width={width}"
            );
        }
    }

    #[test]
    fn header_preserves_workspace_and_full_phase_at_40_columns() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        Arc::make_mut(&mut snapshot.disclosure).workspace.root =
            std::path::PathBuf::from("/tmp/workspace");

        let render_header_row = |snapshot: RenderSnapshot| {
            let mut renderer = Renderer::default();
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 12)).unwrap();
            terminal
                .draw(|frame| renderer.render(frame, &snapshot))
                .unwrap();
            terminal.backend().buffer().content()[..40]
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };

        let ready = render_header_row(snapshot.clone());
        assert!(ready.contains("CodePursuit"), "Ready header: {ready}");
        assert!(ready.contains("workspace"), "Ready header: {ready}");

        let mut child_pending = snapshot.clone();
        child_pending.coding_child_response_pending = true;
        let child = render_header_row(child_pending);
        assert!(child.contains("CP"), "Child phase header: {child}");
        assert!(child.contains("workspace"), "Child phase header: {child}");
        assert!(
            child.contains("Waiting for child"),
            "Child phase header: {child}"
        );

        let mut approval_pending = snapshot;
        Arc::make_mut(&mut approval_pending.view).runtime.turn =
            Some(crate::interface::TurnSnapshot {
                turn_id: codepursuit_protocol::TurnId::new("header-approval-turn").unwrap(),
                state: SnapshotTurnState::Active,
                pending_approvals: vec![crate::interface::ApprovalSnapshot {
                    approval_id: codepursuit_protocol::ApprovalId::new("header-approval").unwrap(),
                    tool_call_id: codepursuit_protocol::ToolCallId::new("header-tool-call")
                        .unwrap(),
                    intent_digest: "sha256:header-approval".to_owned(),
                }],
                pending_interaction: None,
            });
        let approval = render_header_row(approval_pending);
        assert!(approval.contains("CP"), "Approval phase header: {approval}");
        assert!(
            approval.contains("workspace"),
            "Approval phase header: {approval}"
        );
        assert!(
            approval.contains("Waiting for approval"),
            "Approval phase header: {approval}"
        );
    }

    #[test]
    fn changes_entry_layout_keeps_deep_cwd_suffixes_distinct_in_24_rows() {
        let primary = codepursuit_protocol::WorkspaceId::new("n22-flow-primary").unwrap();
        let linked = codepursuit_protocol::WorkspaceId::new("n22-flow-linked").unwrap();
        let changes = ChangesSnapshot {
            workspace_id: primary.clone(),
            scope: ChangeScope::Worktree,
            managed_mode: false,
            listing: Some(Arc::new(ChangeListing {
                workspace_id: primary.clone(),
                scope: ChangeScope::Worktree,
                base_commit: None,
                head_commit: None,
                base_ref_commit: None,
                files: Vec::new(),
            })),
            query: String::new(),
            filter_editing: false,
            matching_files: Arc::new(Vec::new()),
            selected: 0,
            list_scroll: 0,
            patch: None,
            patch_scroll: 0,
            loading: false,
            error: None,
            verifications: Arc::new(vec![
                RecordedVerification {
                    turn_id: codepursuit_protocol::TurnId::new("entry-primary-turn").unwrap(),
                    tool_call_id: codepursuit_protocol::ToolCallId::new("entry-primary-call")
                        .unwrap(),
                    command: "cargo test".to_owned(),
                    conclusion: "passed".to_owned(),
                    exit_code: Some(0),
                    elapsed_ms: None,
                    workspace_ids: Some(vec![primary.clone(), linked.clone()]),
                    cwd_workspace_id: Some(primary),
                    cwd: Some(
                        "packages/shared/vendor/generated/cache/sources/target/release-alpha"
                            .to_owned(),
                    ),
                    subsequent_edit: None,
                    uncertain_edit: None,
                    background: None,
                    file_baseline: None,
                },
                RecordedVerification {
                    turn_id: codepursuit_protocol::TurnId::new("entry-linked-turn").unwrap(),
                    tool_call_id: codepursuit_protocol::ToolCallId::new("entry-linked-call")
                        .unwrap(),
                    command: "cargo test".to_owned(),
                    conclusion: "passed".to_owned(),
                    exit_code: Some(0),
                    elapsed_ms: None,
                    workspace_ids: Some(vec![
                        codepursuit_protocol::WorkspaceId::new("n22-flow-primary").unwrap(),
                        linked.clone(),
                    ]),
                    cwd_workspace_id: Some(linked),
                    cwd: Some(
                        "packages/shared/vendor/generated/cache/sources/target/release-beta"
                            .to_owned(),
                    ),
                    subsequent_edit: None,
                    uncertain_edit: None,
                    background: None,
                    file_baseline: None,
                },
            ]),
        };

        for width in [80, 100] {
            let adapter = crate::tui::tests::adapter(&[]);
            adapter.draw().unwrap();
            let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
            snapshot.changes = Some(changes.clone());
            let mut renderer = Renderer::default();
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            terminal
                .draw(|frame| renderer.render(frame, &snapshot))
                .unwrap();
            let rendered = terminal
                .backend()
                .buffer()
                .content()
                .chunks(usize::from(width))
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(
                changes_layout(Rect::new(0, 0, width, 24), &changes.verifications)
                    .verification
                    .unwrap()
                    .height,
                9
            );
            assert_eq!(
                rendered
                    .matches("visible roots=[n22-flow-primary,n22-flow-linked]")
                    .count(),
                2,
                "width={width}\n{rendered}"
            );
            assert!(rendered.contains("cwd=…"), "width={width}\n{rendered}");
            assert!(
                rendered.contains("release-alpha"),
                "width={width}\n{rendered}"
            );
            assert!(
                rendered.contains("release-beta"),
                "width={width}\n{rendered}"
            );
        }
    }

    #[test]
    fn multiline_startup_disclosure_renders_all_loopback_details() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        let notice = "Loopback HTTP service: http://127.0.0.1:4310\nNo TLS · no authentication\nData sent: conversation and Workspace context";
        snapshot.notice = Some(notice.to_owned());
        let area = Rect::new(0, 0, 40, 40);
        let wrapped_height = notice_paragraph(notice).line_count(area.width);
        assert!(wrapped_height > notice.lines().count());
        assert_eq!(main_stack_layout(&snapshot, None, area).notice_height, 2);

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(area.width, area.height))
                .unwrap();
        let mut renderer = Renderer::default();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content()
            .chunks(usize::from(area.width))
            .map(|row| {
                row.iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.contains("F3 details"), "{text}");
        snapshot.service_status_title = Some("Notice".to_owned());
        snapshot.service_status = Some(Arc::new(notice.lines().map(str::to_owned).collect()));
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content()
            .chunks(usize::from(area.width))
            .map(|row| {
                row.iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.contains("http://127.0."), "{text}");
        assert!(text.contains("0.1:4310"), "{text}");
        assert!(text.contains("No TLS · no authentication"), "{text}");
        assert!(
            text.contains("Data sent: conversation") && text.contains("Workspace context"),
            "{text}"
        );
    }

    #[test]
    fn multiline_question_keeps_wide_text_and_narrow_window_controls_readable() {
        let mut snapshot = crate::tui::tests::adapter(&[]).render_snapshot();
        Arc::make_mut(&mut snapshot.disclosure).workspace.root = "/tmp/票据".into();
        Arc::make_mut(&mut snapshot.view).runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: codepursuit_protocol::TurnId::new("invoice").unwrap(),
            state: SnapshotTurnState::Active,
            pending_approvals: Vec::new(),
            pending_interaction: Some(crate::interface::UserInteractionSnapshot {
                tool_call_id: codepursuit_protocol::ToolCallId::new("tax").unwrap(),
                intent_digest: "invoice-digest".to_owned(),
                question: "票据金额\n净额为十二元\n税额为两元".to_owned(),
                choices: Some(vec!["按原价\n另列税额".to_owned(), "显示含税价".to_owned()]),
            }),
        });
        let render = |width, height| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| Renderer::default().render(frame, &snapshot))
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .chunks_exact(usize::from(width))
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };
        let wide = render(80, 24);
        let body = wide
            .iter()
            .map(|row| row.replace(' ', ""))
            .collect::<Vec<_>>();
        assert!(
            body.windows(6).any(|rows| rows
                == [
                    "│票据金额│",
                    "│净额为十二元│",
                    "│税额为两元│",
                    "│1.按原价│",
                    "│另列税额│",
                    "│2.显示含税价│",
                ]),
            "{wide:?}"
        );
        let narrow = render(26, 13);
        assert!(narrow[0].replace(' ', "").contains("票据"));
        assert!(narrow[0].ends_with(" Waiting for input"));
        assert_eq!(narrow[11].trim(), "Enter answer · PgUp/Dn");
    }

    #[test]
    fn long_notice_and_question_keep_input_and_action_visible_at_80_by_24() {
        let mut adapter = crate::tui::tests::adapter(&[]);
        adapter.input = Arc::new("CURSOR_VISIBLE".to_owned());
        adapter.input_cursor = adapter.input.len();
        adapter.attachments.push(
            codepursuit_core::InputAttachmentPath::new("notes.txt")
                .unwrap()
                .into(),
        );
        adapter.notice = Some("long notice ".repeat(80));
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        Arc::make_mut(&mut snapshot.view).runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: codepursuit_protocol::TurnId::new("layout-question").unwrap(),
            state: SnapshotTurnState::Active,
            pending_approvals: Vec::new(),
            pending_interaction: Some(crate::interface::UserInteractionSnapshot {
                tool_call_id: codepursuit_protocol::ToolCallId::new("layout-tool").unwrap(),
                intent_digest: "layout-question-digest".to_owned(),
                question: "long question ".repeat(100),
                choices: None,
            }),
        });
        snapshot.queued_inputs.push_back(super::super::QueuedInput {
            queue_id: "queued".to_owned(),
            input: "queued".to_owned(),
            attachments: Vec::new(),
            guidance: false,
            blocked: false,
        });
        snapshot.recovery_items = Arc::new(vec![codepursuit_storage::RecoveredInput {
            recovery_id: "recover".to_owned(),
            version: 0,
            input: "old".to_owned(),
            attachments: Vec::new(),
            captured_attachments: Vec::new(),
            state: codepursuit_storage::RecoveredInputState::Rejected,
            attempt: codepursuit_storage::InputAttempt::Enqueue {
                queue_id: "old".to_owned(),
            },
            reason: None,
        }]);
        snapshot.inspector_scroll = u16::MAX;
        let area = Rect::new(0, 0, 80, 24);
        let action = project_action(&snapshot).unwrap();
        let stack = main_stack_layout(&snapshot, Some(&action), area);
        assert!(stack.composer_height >= 4);
        assert!(stack.action_height >= 4);
        assert_eq!(stack.notice_height, 2);
        assert_eq!(stack.queue_height, 1);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| Renderer::default().render(frame, &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("CURSOR_VISIBLE"), "{text}");
        assert!(
            text.contains("Enter submits · /answer TEXT sends literal text · Esc interrupts Turn"),
            "{text}"
        );
        assert!(text.contains("F3 details"), "{text}");
        assert!(text.contains("Recover 1"), "{text}");
        let mut narrow = ratatui::Terminal::new(ratatui::backend::TestBackend::new(52, 6)).unwrap();
        narrow
            .draw(|frame| render_action(frame, frame.area(), &action, 0, &snapshot))
            .unwrap();
        let text = narrow
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("Enter answer · Esc interrupt"), "{text}");

        snapshot.composer_selection = vec![0..6, 7..14];
        let screen = terminal
            .draw(|frame| Renderer::default().render(frame, &snapshot))
            .unwrap();
        let text = screen
            .buffer
            .content()
            .iter()
            .map(Cell::symbol)
            .collect::<String>();
        assert!(text.contains("2 selected"), "{text}");
        assert!(text.contains("Alt+M"), "{text}");
        assert!(text.contains("Ctrl+_"), "{text}");
    }

    #[test]
    fn failed_draft_save_keeps_input_and_retry_visible_in_a_narrow_terminal() {
        let mut adapter = crate::tui::tests::adapter(&[]);
        adapter.input = Arc::new("n15 PTY draft survives restart".to_owned());
        adapter.input_cursor = adapter.input.len();
        adapter.attachments.push(
            codepursuit_core::InputAttachmentPath::new("src/main.rs")
                .unwrap()
                .into(),
        );
        adapter.problem = Some(InterfaceProblem {
            code: "input_draft.save_failed".to_owned(),
            message: "Could not save the unsent input draft: forced failure".to_owned(),
            cause_class: crate::interface::InterfaceCauseClass::Recovery,
            remediation: "Retry saving".to_owned(),
        });
        adapter.notice = Some("Unsent input was not saved; it is still editable.".to_owned());
        let snapshot = adapter.render_snapshot();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(34, 12)).unwrap();
        terminal
            .draw(|frame| Renderer::default().render(frame, &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        for part in [
            "Draft not saved",
            "Unsent input was not saved",
            "Ctrl+Q retry",
            "n15",
            "PTY",
            "draft",
            "survives",
            "restart",
            "src/main.rs",
        ] {
            assert!(text.contains(part), "missing {part:?}: {text}");
        }
    }

    #[test]
    fn image_option_picker_keeps_digest_prefixes_visible_at_80_columns() {
        let choice = |effect_id: &str, digest: char| crate::tui::ToolImageChoice {
            effect_id: codepursuit_protocol::EffectId::new(effect_id).unwrap(),
            ordinal: 0,
            reference: codepursuit_protocol::ToolImageReference {
                digest: digest.to_string().repeat(64),
                size_bytes: 128,
                media_type: "image/png".to_owned(),
            },
            sensitivity: codepursuit_protocol::ToolResultSensitivity::Workspace,
        };
        let choices = [
            choice("preview-effect-with-a-long-identifier-first", 'a'),
            choice("preview-effect-with-a-long-identifier-second", 'b'),
        ];
        let options = choices
            .iter()
            .enumerate()
            .map(|(index, choice)| crate::model_settings::SettingChoice {
                value: index.to_string(),
                label: choice.picker_label(),
            })
            .collect();
        let picker = crate::tui::option_picker::OptionPicker::new(
            crate::tui::option_picker::OptionPickerKind::ToolImage,
            "Tool result images",
            "Select an exact retained image reference",
            options,
            "0".to_owned(),
        );
        let snapshot = picker.snapshot();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 10)).unwrap();
        terminal
            .draw(|frame| render_option_picker(frame, frame.area(), &snapshot))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        assert!(text.contains("image 1 · sha256:aaaaaaaaaaaa…"), "{text}");
        assert!(text.contains("image/png · 128 bytes"), "{text}");
        assert!(text.contains("image 1 · sha256:bbbbbbbbbbbb…"), "{text}");
    }

    fn whole_attachment(path: &str) -> InputAttachmentSelection {
        InputAttachmentSelection::from(InputAttachmentPath::new(path).unwrap())
    }

    #[test]
    fn anthropic_draft_image_status_preserves_attachment_and_input_coordinates() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        snapshot.input = Arc::new("a\nb".to_owned());
        snapshot.input_cursor = 2;
        snapshot.composer_selection = vec![0..1, 2..3];
        snapshot.attachments = vec![whole_attachment("notes.md")];
        snapshot.image_input_supported = Some(false);
        let provider = &mut Arc::make_mut(&mut snapshot.disclosure).provider;
        provider.kind = "anthropic".to_owned();
        provider.api_surface = "messages".to_owned();

        for width in [80, 132] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 40)).unwrap();
            let mut renderer = Renderer::default();
            terminal
                .draw(|frame| renderer.render(frame, &snapshot))
                .unwrap();
            let text = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(text.contains("notes.md"), "width={width}: {text}");
            assert!(
                text.contains("Model images: reported unsupported"),
                "width={width}: {text}"
            );
            assert!(
                text.contains("/model to refresh or change model"),
                "width={width}: {text}"
            );

            let interactions = renderer.interactions.lock().unwrap();
            let hit = interactions.composer.as_ref().unwrap();
            assert_eq!(hit.prefix_rows, 2);
            assert_eq!(
                hit.position(&snapshot.input, hit.area.x + 2, hit.area.y + 2),
                Some(0)
            );
            assert!(
                terminal
                    .backend()
                    .buffer()
                    .cell((hit.area.x + 2, hit.area.y + 2))
                    .unwrap()
                    .modifier
                    .contains(Modifier::REVERSED)
            );
            let buffer = terminal.backend().buffer();
            assert!(
                buffer[(hit.area.x + 2, hit.area.y + 3)]
                    .modifier
                    .contains(Modifier::REVERSED)
            );
            assert!(
                !buffer[(hit.area.x + 2, hit.area.y)]
                    .modifier
                    .contains(Modifier::REVERSED)
            );
        }

        let provider = &mut Arc::make_mut(&mut snapshot.disclosure).provider;
        provider.kind = "openai".to_owned();
        provider.api_surface = "responses".to_owned();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 40)).unwrap();
        let mut renderer = Renderer::default();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(!text.contains("Model images"), "{text}");
        assert_eq!(
            renderer
                .interactions
                .lock()
                .unwrap()
                .composer
                .as_ref()
                .unwrap()
                .prefix_rows,
            1
        );
    }

    #[test]
    fn selected_newline_marks_the_end_of_the_hard_line() {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(6, 2)).unwrap();
        let rows = InputRows::new("a\nb", 6);
        let screen = terminal
            .draw(|frame| {
                paint_composer_selection(
                    frame,
                    frame.area(),
                    &rows,
                    std::slice::from_ref(&(1..2)),
                    0,
                );
            })
            .unwrap();
        assert!(screen.buffer[(1, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!screen.buffer[(0, 1)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn selection_follows_the_visible_note_and_switches_back_to_the_draft() {
        let mut snapshot = crate::tui::tests::adapter(&[]).render_snapshot();
        snapshot.input = Arc::new("a-b+c".to_owned());
        snapshot.input_cursor = snapshot.input.len();
        let prefix = "hidden\n".repeat(10);
        let note = format!("{prefix}甲-e\u{301}!");
        snapshot.approval_note_editor = Some((note.clone(), note.len(), false, false));
        let start = prefix.len();
        snapshot.composer_selection = vec![0..6, start..start + 3, start + 4..note.len() - 1];
        let mut renderer = Renderer::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        let screen = terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let buffer = screen.buffer;
        let visible = buffer
            .content()
            .iter()
            .map(Cell::symbol)
            .collect::<String>();
        assert!(visible.contains("3 selected"), "{visible}");
        assert!(visible.contains("Enter deny · Esc deselect"), "{visible}");
        assert!(!visible.contains("a-b+c"));
        let (x, y) = buffer.pos_of(
            buffer
                .content()
                .iter()
                .position(|cell| cell.symbol() == "甲")
                .unwrap(),
        );
        assert_eq!(buffer[(x + 3, y)].symbol(), "e\u{301}");
        for (dx, selected) in [true, true, false, true, false].into_iter().enumerate() {
            assert_eq!(
                buffer[(x + dx as u16, y)]
                    .modifier
                    .contains(Modifier::REVERSED),
                selected,
                "note column {dx}"
            );
        }

        snapshot.approval_note_editor = None;
        snapshot.composer_selection = vec![0..1, 4..5];
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let interactions = renderer.interactions.lock().unwrap();
        let area = interactions.composer.as_ref().unwrap().area;
        let row = area.y;
        for (dx, selected) in [false, false, true, false, false, false, true]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                buffer[(area.x + dx as u16, row)]
                    .modifier
                    .contains(Modifier::REVERSED),
                selected,
                "draft column {dx}"
            );
        }
    }

    #[test]
    fn approval_note_editor_scrolls_its_wrapped_tail_and_cursor_into_view() {
        let text = "first\nsecond\nthird\nfourth\nlast";
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();
        terminal
            .draw(|frame| {
                render_approval_note_editor(
                    frame,
                    frame.area(),
                    (text, text.len(), false, false),
                    &[],
                    None,
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rendered = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("third"), "{rendered}");
        assert!(rendered.contains("fourth"), "{rendered}");
        assert!(rendered.contains("last"), "{rendered}");
        assert!(!rendered.contains("first"), "{rendered}");
        let cursor = terminal.get_cursor_position().unwrap();
        assert_eq!((cursor.x, cursor.y), (7, 5));
    }

    #[test]
    fn small_approval_note_editor_keeps_the_cancel_hint_visible() {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 8)).unwrap();
        terminal
            .draw(|frame| {
                render_approval_note_editor(frame, frame.area(), ("", 0, false, false), &[], None)
            })
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("Deny with note"), "{rendered}");
        assert!(rendered.contains("Esc cancel"), "{rendered}");
    }

    #[test]
    fn expired_approval_note_shows_copy_and_discard_without_submit_hint() {
        let note = "rerun after fixing auth";
        let mut small = ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 8)).unwrap();
        small
            .draw(|frame| {
                render_approval_note_editor(
                    frame,
                    frame.area(),
                    (note, note.len(), true, true),
                    &[],
                    Some("duplicate expiry notice"),
                )
            })
            .unwrap();
        let small_text = small
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(small_text.contains("Expired note"), "{small_text}");
        assert!(
            small_text.contains("Enlarge to view · Esc discard"),
            "{small_text}"
        );
        assert!(!small_text.contains("Enter deny"), "{small_text}");
        assert!(
            !small_text.contains("duplicate expiry notice"),
            "{small_text}"
        );

        let mut compact =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 12)).unwrap();
        compact
            .draw(|frame| {
                render_approval_note_editor(
                    frame,
                    frame.area(),
                    (note, note.len(), true, true),
                    &[],
                    Some("duplicate expiry notice"),
                )
            })
            .unwrap();
        let compact_text = compact
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(
            compact_text.contains("Expired · note kept · Esc discard"),
            "{compact_text}"
        );
        assert!(
            compact_text.contains("Copy note if needed"),
            "{compact_text}"
        );
        assert!(compact_text.contains(note), "{compact_text}");
        assert!(!compact_text.contains("Enter deny"), "{compact_text}");
        assert!(
            !compact_text.contains("duplicate expiry notice"),
            "{compact_text}"
        );

        let adapter = crate::tui::tests::adapter(&[]);
        let mut snapshot = adapter.render_snapshot();
        snapshot.approval_note_editor = Some((note.to_owned(), note.len(), true, true));
        let mut footer = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 1)).unwrap();
        footer
            .draw(|frame| render_footer(frame, frame.area(), &snapshot, None, false, false))
            .unwrap();
        let footer_text = footer
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(footer_text.contains("Esc discard"), "{footer_text}");
        assert!(footer_text.contains("copy if needed"), "{footer_text}");
        assert!(!footer_text.contains("Enter deny"), "{footer_text}");
    }

    #[test]
    fn model_picker_details_show_reported_image_support_for_anthropic_models() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        snapshot.model_picker = Some(
            crate::tui::model_picker::ModelPicker::new(
                vec![codepursuit_providers::AvailableModel {
                    id: "claude-fixture".to_owned(),
                    name: Some("Claude Fixture".to_owned()),
                    context_tokens: None,
                    input_tokens: None,
                    output_tokens: None,
                    effort_tokens: Vec::new(),
                    anthropic_thinking_adaptive: None,
                    anthropic_thinking_enabled: None,
                    anthropic_image_input_supported: Some(false),
                }],
                "claude-fixture",
                true,
            )
            .snapshot(),
        );

        for width in [80, 132] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 40)).unwrap();
            let mut renderer = Renderer::default();
            terminal
                .draw(|frame| renderer.render(frame, &snapshot))
                .unwrap();
            let text = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(
                text.contains("Model images: reported unsupported"),
                "{text}"
            );
        }
    }

    #[test]
    fn session_inspector_shows_current_model_image_support_without_provider_disclosure_fields() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        snapshot.image_input_supported = None;
        snapshot.instruction_status_lines = vec![
            "Automatic rules and Skill metadata: Personal rules and Skills only (personal)"
                .to_owned(),
            "Rule source: Personal AGENTS.md · scope All workspaces · automatic loading permitted by policy · /home/example/.config/codepursuit/AGENTS.md"
                .to_owned(),
        ];
        {
            let provider = &mut Arc::make_mut(&mut snapshot.disclosure).provider;
            provider.kind = "anthropic".to_owned();
            provider.api_surface = "messages".to_owned();
        }

        let (_, lines) = detail::inspector_content(&snapshot, InspectorTarget::Session);
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Model images"), "{text}");
        assert!(text.contains("unknown; /model to refresh"), "{text}");
        assert!(text.contains("Rules and Skills"), "{text}");
        assert!(text.contains("Personal AGENTS.md"), "{text}");

        {
            let provider = &mut Arc::make_mut(&mut snapshot.disclosure).provider;
            provider.kind = "openai".to_owned();
            provider.api_surface = "responses".to_owned();
        }
        let (_, lines) = detail::inspector_content(&snapshot, InspectorTarget::Session);
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("Model images"), "{text}");
    }

    #[test]
    fn anthropic_thinking_footer_keeps_the_setting_and_a_short_support_marker() {
        assert_eq!(
            display_anthropic_thinking(
                "default (native; omitted; adaptive: reported supported; enabled: unknown)"
            ),
            "default"
        );
        assert_eq!(
            display_anthropic_thinking("adaptive (reported supported)"),
            "adaptive"
        );
        assert_eq!(
            display_anthropic_thinking("adaptive (unknown)"),
            "adaptive?"
        );
        assert_eq!(
            display_anthropic_thinking(
                "enabled 4096 (reported not supported); use /thinking default, /model to refresh, or choose another model"
            ),
            "enabled 4096!"
        );
    }

    #[test]
    fn completed_local_rewind_is_ready_but_interrupted_turns_stay_interrupted() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        let view = Arc::make_mut(&mut snapshot.view);
        let turn_id = codepursuit_protocol::TurnId::new("phase-local-rewind-turn").unwrap();
        let rewind_attempt_id = crate::rewind::rewind_attempt_id(&view.session_id);
        view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id,
            state: SnapshotTurnState::Interrupted,
            pending_approvals: Vec::new(),
            pending_interaction: None,
        });
        view.current_attempt = Some(crate::view::AttemptView {
            actual_service_tier: None,
            actual_speed: None,
            attempt_id: rewind_attempt_id.clone(),
            outcome: Some(crate::view::ModelAttemptOutcomeView::Completed),
            terminal_cause: None,
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            dispatch_not_started: None,
            response_rejection: None,
            usage: Vec::new(),
            diagnostics: Vec::new(),
        });

        assert_eq!(phase(&snapshot).0, "Ready");

        let view = Arc::make_mut(&mut snapshot.view);
        view.current_attempt.as_mut().unwrap().outcome =
            Some(crate::view::ModelAttemptOutcomeView::Failed);
        assert_eq!(phase(&snapshot).0, "Interrupted");

        let view = Arc::make_mut(&mut snapshot.view);
        view.current_attempt.as_mut().unwrap().outcome =
            Some(crate::view::ModelAttemptOutcomeView::Completed);
        view.current_attempt.as_mut().unwrap().attempt_id =
            codepursuit_protocol::ModelAttemptId::new("ordinary-attempt").unwrap();
        assert_eq!(phase(&snapshot).0, "Interrupted");

        let view = Arc::make_mut(&mut snapshot.view);
        view.current_attempt.as_mut().unwrap().attempt_id = rewind_attempt_id;
        view.runtime.turn.as_mut().unwrap().state = SnapshotTurnState::RecoveryRequired;
        assert_eq!(phase(&snapshot).0, "Recovery required");

        let view = Arc::make_mut(&mut snapshot.view);
        view.runtime.turn.as_mut().unwrap().state = SnapshotTurnState::Failed;
        view.runtime.current_turn_failure_reason =
            Some(codepursuit_protocol::TurnFailureReason::ToolFeedbackLimit { limit: 16 });
        assert_eq!(phase(&snapshot).0, "Tool feedback limit");
        let feedback_footer = footer_status(&snapshot, 45);
        assert_eq!(feedback_footer, "Limit 16 · edits kept · new Turn");
        assert_eq!(footer_status(&snapshot, 35), feedback_footer);
    }

    #[test]
    fn recovery_footer_keeps_primary_actions_at_80_by_24() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        let provider = &mut Arc::make_mut(&mut snapshot.disclosure).provider;
        provider.model = "deepseek-v4-flash".to_owned();
        provider.reasoning_effort = Some("high".to_owned());
        let item = codepursuit_storage::RecoveredInput {
            recovery_id: "session-recovery-footer:input:queue-00000001".to_owned(),
            version: 1,
            input: "RECOVERY_FOOTER_PREVIEW".to_owned(),
            attachments: Vec::new(),
            captured_attachments: Vec::new(),
            state: codepursuit_storage::RecoveredInputState::Rejected,
            attempt: codepursuit_storage::InputAttempt::Enqueue {
                queue_id: "queue-00000001".to_owned(),
            },
            reason: Some("The follow-up queue is full.".to_owned()),
        };
        let panels = [
            (
                RecoveryPanel::List {
                    selected: Some(item.recovery_id.clone()),
                    scroll: 0,
                },
                "Enter edit",
                "Esc back",
            ),
            (
                RecoveryPanel::Edit(crate::tui::input_recovery::RecoveryEditor {
                    id: item.recovery_id.clone(),
                    base_version: item.version,
                    edit_version: 0,
                    input: Arc::new(item.input.clone()),
                    cursor: item.input.len(),
                    selection: None,
                    scroll: usize::MAX,
                    attachments: Vec::new(),
                    attachment_line: None,
                }),
                "Enter save",
                "Esc cancel",
            ),
        ];
        snapshot.recovery_items = Arc::new(vec![item]);
        for (panel, primary_action, return_action) in panels {
            snapshot.recovery_panel = Some(panel);
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
            terminal
                .draw(|frame| Renderer::default().render(frame, &snapshot))
                .unwrap();
            let rows = terminal
                .backend()
                .buffer()
                .content()
                .chunks(80)
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>();
            assert!(
                rows.iter()
                    .any(|row| row.contains("RECOVERY_FOOTER_PREVIEW"))
            );
            let footer = rows.last().unwrap();
            for hint in [primary_action, return_action] {
                assert!(
                    footer.contains(hint),
                    "missing {hint:?} in footer: {footer}"
                );
            }
        }
    }

    #[test]
    fn recovery_edit_footer_keeps_save_and_cancel_at_52_columns() {
        let adapter = crate::tui::tests::adapter(&[]);
        let mut snapshot = adapter.render_snapshot();
        snapshot.recovery_panel = Some(RecoveryPanel::Edit(
            crate::tui::input_recovery::RecoveryEditor {
                id: "recovered".to_owned(),
                base_version: 0,
                edit_version: 1,
                input: Arc::new("edited".to_owned()),
                cursor: 6,
                selection: None,
                scroll: 0,
                attachments: Vec::new(),
                attachment_line: None,
            },
        ));
        snapshot.recovery_draft_status = Some("Recovery edit pending");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(52, 1)).unwrap();
        terminal
            .draw(|frame| render_footer(frame, frame.area(), &snapshot, None, false, false))
            .unwrap();
        let footer: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(footer.contains("Enter save"), "{footer}");
        assert!(footer.contains("Esc cancel"), "{footer}");
    }

    #[test]
    fn footer_preserves_current_state_and_actions_at_narrow_width() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        Arc::make_mut(&mut snapshot.disclosure)
            .provider
            .reasoning_effort = Some("native default (capability unknown)".to_owned());
        Arc::make_mut(&mut snapshot.disclosure).collaboration_mode = "build";
        snapshot.goal_status = Some("GOAL COMPLETE".to_owned());

        let idle = footer_status(&snapshot, 80);
        assert!(idle.contains(&snapshot.disclosure.provider.model), "{idle}");
        assert!(idle.contains(snapshot.disclosure.approval_policy), "{idle}");
        assert!(!idle.contains("BUILD"), "{idle}");
        assert!(!idle.contains("default"), "{idle}");
        assert!(!idle.contains("GOAL COMPLETE"), "{idle}");

        Arc::make_mut(&mut snapshot.disclosure).collaboration_mode = "plan";
        snapshot.goal_status = None;
        let plan = footer_status(&snapshot, 80);
        assert!(plan.contains("PLAN"), "{plan}");
        assert!(!plan.contains("GOAL"), "{plan}");

        Arc::make_mut(&mut snapshot.disclosure).collaboration_mode = "build";
        snapshot.goal_status = Some("GOAL PAUSED".to_owned());
        let goal = footer_status(&snapshot, 80);
        assert!(goal.contains("GOAL PAUSED"), "{goal}");
        assert!(!goal.contains("BUILD"), "{goal}");

        Arc::make_mut(&mut snapshot.disclosure).provider.model =
            "a-very-long-provider-model-name".to_owned();
        Arc::make_mut(&mut snapshot.disclosure)
            .provider
            .reasoning_effort = Some("configured medium (support unconfirmed)".to_owned());
        Arc::make_mut(&mut snapshot.disclosure).collaboration_mode = "plan";
        snapshot.goal_status = Some("GOAL BLOCKED".to_owned());
        let narrow = footer_status(&snapshot, 45);
        assert!(narrow.contains("PLAN"), "{narrow}");
        assert!(narrow.contains("GOAL BLOCKED"), "{narrow}");
        assert!(narrow.contains("medium?"), "{narrow}");
        assert!(
            narrow.contains(snapshot.disclosure.approval_policy),
            "{narrow}"
        );
        assert!(!narrow.contains("BUILD"), "{narrow}");

        let tighter = footer_status(&snapshot, 35);
        assert!(tighter.contains("PLAN"), "{tighter}");
        assert!(tighter.contains("GOAL BLOCKED"), "{tighter}");
        assert!(
            tighter.contains(snapshot.disclosure.approval_policy),
            "{tighter}"
        );
        assert!(!tighter.contains("medium?"), "{tighter}");

        snapshot.coding_child_response_pending = true;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(45, 1)).unwrap();
        terminal
            .draw(|frame| render_footer(frame, frame.area(), &snapshot, None, false, false))
            .unwrap();
        let action_row: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            action_row.contains("Waiting for child response"),
            "{action_row}"
        );
        assert!(action_row.contains("Esc interrupt"), "{action_row}");
        assert!(
            !action_row.contains(&snapshot.disclosure.provider.model),
            "{action_row}"
        );
    }

    #[test]
    fn approval_footer_keeps_decisions_visible_at_narrow_widths() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        snapshot.interactive_approval = true;
        Arc::make_mut(&mut snapshot.view).runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: codepursuit_protocol::TurnId::new("repeat-footer-turn").unwrap(),
            state: SnapshotTurnState::Active,
            pending_approvals: vec![crate::interface::ApprovalSnapshot {
                approval_id: codepursuit_protocol::ApprovalId::new("repeat-footer-approval")
                    .unwrap(),
                tool_call_id: codepursuit_protocol::ToolCallId::new("repeat-footer-call").unwrap(),
                intent_digest: "sha256:repeat-footer-intent".to_owned(),
            }],
            pending_interaction: None,
        });
        let action = project_action(&snapshot).expect("pending approval has an action card");

        for (name, can_edit, can_repeat, narrow_hints) in [
            (
                "ordinary",
                false,
                false,
                ["Y allow once", "N deny", "R deny with note", "", ""],
            ),
            (
                "file edits",
                true,
                false,
                ["Y allow once", "A edits", "N deny", "R note", ""],
            ),
            (
                "repeat MCP",
                false,
                true,
                ["Y allow once", "P repeat to close", "N deny", "R note", ""],
            ),
        ] {
            snapshot.can_allow_turn_edits = can_edit;
            snapshot.can_allow_repeated_mcp_call = can_repeat;
            for width in [52, 80, 100] {
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 1)).unwrap();
                terminal
                    .draw(|frame| {
                        render_footer(frame, frame.area(), &snapshot, Some(&action), false, false)
                    })
                    .unwrap();
                let action_row: String = terminal
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                if width == 52 {
                    for hint in narrow_hints.into_iter().filter(|hint| !hint.is_empty()) {
                        assert!(
                            action_row.contains(hint),
                            "approval={name}, width={width}, missing {hint:?}: {action_row}"
                        );
                    }
                } else {
                    assert!(
                        action_row.contains("PgUp/Dn"),
                        "approval={name}, width={width}: {action_row}"
                    );
                    assert!(
                        action_row.contains("Ctrl+O inspect"),
                        "approval={name}, width={width}: {action_row}"
                    );
                    assert!(
                        action_row.contains("N deny"),
                        "approval={name}, width={width}: {action_row}"
                    );
                    assert!(
                        action_row.contains("R "),
                        "approval={name}, width={width}: {action_row}"
                    );
                    if can_edit {
                        assert!(
                            action_row.contains("A edits"),
                            "approval={name}, width={width}: {action_row}"
                        );
                    }
                    if can_repeat {
                        assert!(
                            action_row.contains("P repeat until close"),
                            "approval={name}, width={width}: {action_row}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn slash_commands_are_discoverable_and_completable() {
        assert!(command_menu_active("/"));
        assert!(!command_menu_active("/compact "));
        assert!(!command_menu_active("/\n"));
        assert_eq!(command_completion("/sta", 0), Some("/status"));
        assert_eq!(command_completion("/mc", 0), Some("/mcp"));
        assert_eq!(command_completion("/conf", 0), Some("/config"));
        assert_eq!(command_completion("/rename", 0), Some("/rename"));
        assert_eq!(command_completion("/ls", 0), Some("/lsp"));
        assert_eq!(command_completion("/pl", 0), Some("/plan"));
        assert_eq!(command_completion("/skill", 0), Some("/skill"));
        assert_eq!(command_completion("/templ", 0), Some("/template"));
        assert_eq!(command_match_count("/q"), 1);
        assert!(!command_menu_active("/compact keep failures"));
    }

    #[test]
    fn first_help_screen_shows_how_to_send_resume_and_read_task_errors() {
        let area = Rect::new(0, 0, 80, 24);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| render_help(frame, area, 0)).unwrap();
        let cursor = terminal.get_cursor_position().unwrap();
        let (_, body, _) = help_layout(area);
        assert_eq!((cursor.x, cursor.y), (body.x, body.y));
        let visible: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        for action in [
            "Enter send",
            "Ctrl+J newline",
            "/interrupt stop this turn and all supervised tasks",
            "/changes",
            "/resume",
            "/new",
            "/exit",
            "/tasks ID",
            "s stdout/stderr",
            "/tasks stop ID",
        ] {
            assert!(visible.contains(action), "{action} missing from {visible}");
        }
    }

    #[test]
    fn template_entry_is_visible_in_help() {
        let area = Rect::new(0, 0, 100, 38);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 38)).unwrap();
        let (limit, _) = help_scroll_bounds(area);
        let mut visible = String::new();
        for scroll in 0..=limit {
            terminal
                .draw(|frame| render_help(frame, area, scroll))
                .unwrap();
            visible = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            if visible.contains("/template NAME [ARGUMENTS]") {
                break;
            }
        }
        assert!(visible.contains("/template NAME [ARGUMENTS]"), "{visible}");
    }

    #[test]
    fn slash_command_search_prefers_names_then_matches_description_words() {
        assert_eq!(command_completion("/帮助", 0), Some("/help"));
        assert_eq!(command_completion("/语言", 0), Some("/language"));
        assert_eq!(command_completion("/usage", 0), Some("/status"));
        assert_eq!(command_completion("/UsAgE", 0), Some("/status"));
        assert_eq!(command_completion("/background", 0), Some("/tasks"));
        assert_eq!(command_completion("/wait", 0), Some("/tasks"));
        assert_eq!(command_completion("/stop", 0), Some("/tasks"));
        assert_eq!(command_completion("/stop", 1), Some("/interrupt"));
        assert_eq!(command_completion("/qui", 0), Some("/exit"));
        assert_eq!(command_completion("/tools", 0), Some("/inspect"));
        assert_eq!(command_completion("/answer", 0), None);
        assert_eq!(command_completion("/comp", 0), Some("/compact"));
        assert!(
            command_matches("/rev")
                .iter()
                .any(|command| command.name == "/review")
        );
        assert!(
            command_matches("/ta")
                .iter()
                .any(|command| command.name == "/tasks")
        );
        assert!(!COMMANDS.iter().any(|command| command.name == "/quit"));
        assert!(command_matches("/quit").is_empty());
        assert_eq!(command_completion("/skill", 0), Some("/skill"));
    }

    #[test]
    fn chinese_command_search_keeps_single_task_stop_first() {
        let names = |query, zh| {
            command_matches_for_ui(query, zh)
                .into_iter()
                .map(|c| c.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names("/停止", true), ["/tasks", "/interrupt"]);
        assert_eq!(names("/stop", true), ["/tasks", "/interrupt"]);
        assert_eq!(names("/后台", true), ["/tasks"]);
        assert!(names("/停止", false).is_empty());
    }

    #[test]
    fn composer_grows_but_stays_bounded() {
        assert_eq!(composer_height("", 80), 3);
        assert_eq!(composer_height(&"line\n".repeat(30), 80), 10);
    }

    #[test]
    fn composer_frame_keeps_cursor_and_click_coordinates_inside_its_border() {
        let mut adapter = crate::tui::tests::adapter(&[]);
        adapter.insert_paste("abc\n猫x");
        adapter.draw().unwrap();
        let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        let area = Rect::new(2, 1, 20, 5);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(24, 8)).unwrap();
        let mut hit = None;
        terminal
            .draw(|frame| hit = Some(render_composer(frame, area, &snapshot, None)))
            .unwrap();
        let hit = hit.expect("composer hit target was returned");
        let buffer = terminal.backend().buffer();
        let symbol = |column, row| buffer.cell((column, row)).unwrap().symbol();

        assert_eq!(symbol(2, 1), "┌");
        assert_eq!(symbol(21, 1), "┐");
        assert_eq!(symbol(2, 3), "│");
        assert_eq!(symbol(21, 3), "│");
        assert_eq!(symbol(2, 5), "└");
        assert_eq!(symbol(21, 5), "┘");
        let cursor = terminal.get_cursor_position().unwrap();
        assert_eq!((cursor.x, cursor.y), (8, 3));
        assert!(hit.contains(7, 3));
        assert!(!hit.contains(2, 3));
        assert_eq!(hit.position(&snapshot.input, 7, 3), Some("abc\n猫".len()));

        let popup = completion_menu_area(Rect::new(0, 0, 24, 8), area, 2);
        assert_eq!(popup.y + popup.height, area.y);
    }

    #[test]
    fn file_completion_is_immediate_ranked_and_token_local() {
        let files = vec![
            "docs/src-notes.md".to_owned(),
            "src/main.rs".to_owned(),
            "src/tui.rs".to_owned(),
        ];
        assert!(completion_menu_active("@", 1, &files, &[]));
        assert_eq!(completion_match_count("open @src", 9, &files, &[]), 3);
        assert_eq!(
            file_completion("open @src", 9, &files, &[], 0),
            Some((5, 9, "@src/tui.rs ".to_owned()))
        );
    }

    #[test]
    fn completed_file_leaves_the_menu_and_replaces_the_whole_token() {
        let files = vec!["src/main.rs".to_owned()];
        let (start, end, replacement) =
            file_completion("open @src/old.rs next", 9, &files, &[], 0).unwrap();
        let mut draft = "open @src/old.rs next".to_owned();
        draft.replace_range(start..end, &replacement);
        assert_eq!(draft, "open @src/main.rs next");
        assert!(!completion_menu_active(
            &draft,
            start + replacement.len(),
            &files,
            &[]
        ));
    }

    #[test]
    fn slash_attachment_completion_uses_the_right_source_and_shell_quotes_paths() {
        let files = vec!["src/main.rs".to_owned(), "docs/设计 note.md".to_owned()];
        let attachments = vec![
            whole_attachment("src/main.rs"),
            whole_attachment("/tmp/设计 note.md"),
        ];

        assert_eq!(
            completion_match_count("/attach ", 8, &files, &attachments),
            2
        );
        assert!(!completion_menu_active(
            "/attachX ",
            "/attachX ".len(),
            &files,
            &attachments,
        ));
        assert!(!completion_menu_active(
            "/attach\n",
            "/attach\n".len(),
            &files,
            &attachments,
        ));
        assert_eq!(
            completion_match_count("/detach note", 11, &files, &attachments),
            1
        );
        assert_eq!(
            completion_match_count(
                "/detach /tmp/设计",
                "/detach /tmp/设计".len(),
                &files,
                &attachments,
            ),
            1
        );
        assert_eq!(
            completion_match_count("open @note", 10, &files, &attachments),
            1
        );
        assert_eq!(
            file_completion("/attach docs/old trailing", 13, &files, &attachments, 0),
            Some((
                8,
                "/attach docs/old trailing".len(),
                "'docs/设计 note.md' ".to_owned()
            ))
        );
        assert_eq!(
            file_completion("/detach note", 11, &files, &attachments, 0),
            Some((8, 12, "'/tmp/设计 note.md' ".to_owned()))
        );
        assert_eq!(
            file_completion("open @note", 10, &files, &attachments, 0),
            Some((5, 10, "@docs/设计 note.md ".to_owned()))
        );
    }

    #[test]
    fn exact_completed_paths_do_not_intercept_the_next_enter() {
        let files = vec!["src/main.rs".to_owned()];
        let attachments = vec![whole_attachment("/tmp/design note.md")];
        assert!(!completion_menu_active(
            "/attach src/main.rs",
            "/attach src/main.rs".len(),
            &files,
            &attachments,
        ));
        assert!(!completion_menu_active(
            "/detach '/tmp/design note.md'",
            "/detach '/tmp/design note.md'".len(),
            &files,
            &attachments,
        ));
        assert!(!completion_menu_active(
            "/detach '/tmp/design note.md' ",
            "/detach '/tmp/design note.md' ".len(),
            &files,
            &attachments,
        ));
    }

    #[test]
    fn narrow_command_menu_keeps_the_selected_item_visible() {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(34, 5)).unwrap();
        let commands = command_matches("/");
        let selected = commands
            .iter()
            .position(|command| command.name == "/changes")
            .unwrap();
        terminal
            .draw(|frame| {
                render_command_menu(
                    frame,
                    frame.area(),
                    &commands,
                    selected,
                    CommandMode::default(),
                )
            })
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("/changes"), "{text}");
    }

    #[test]
    fn command_names_leave_a_spacer_before_descriptions_and_stay_aligned() {
        let commands = [
            COMMANDS
                .iter()
                .find(|command| command.name == "/help")
                .unwrap(),
            COMMANDS
                .iter()
                .find(|command| command.name == "/permissions")
                .unwrap(),
        ];
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 2)).unwrap();
        terminal
            .draw(|frame| {
                render_command_menu(frame, frame.area(), &commands, 0, CommandMode::default())
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row = |row| {
            (0..80)
                .map(|column| buffer.cell((column, row)).unwrap().symbol())
                .collect::<String>()
        };
        let short = row(0);
        let long = row(1);
        let short_description = short.find("show keyboard shortcuts").unwrap();
        let long_description = long
            .find("choose a mode or manage exact-call rules")
            .unwrap();
        assert_eq!(short_description, long_description);
        assert!(long[..long_description].ends_with(' '));
    }

    #[test]
    fn skills_overlay_shows_selection_source_and_catalog_diagnostics() {
        let snapshot = super::super::skills::SkillsSnapshot {
            skills: vec![super::super::skills::SkillEntry {
                name: "release-notes".to_owned(),
                description: "prepare a release summary".to_owned(),
                source: codepursuit_extensions::SkillSource::Personal,
                path: "skills/release-notes/SKILL.md".to_owned(),
                local_path: "/home/example/.config/codepursuit/skills/release-notes/SKILL.md"
                    .to_owned(),
                automatic_enabled: false,
                disable_model_invocation: false,
                invocation_note: None,
                shadows_personal: false,
                coding: Some(codepursuit_extensions::CodingRolePreferences {
                    model: Some("code-model".to_owned()),
                    effort: codepursuit_extensions::CodingRoleEffort::Default,
                }),
            }],
            selected: 0,
            query: "release".to_owned(),
            issues: vec![".agents/skills/broken/SKILL.md: invalid frontmatter".to_owned()],
            truncated: true,
            shadowed_names: vec!["broken".to_owned()],
            policy: "disabled".to_owned(),
        };
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| render_skills(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Skills · disabled"), "{text}");
        assert!(text.contains("release-notes"), "{text}");
        assert!(text.contains("SKILL.md"), "{text}");
        assert!(text.contains("Personal"), "{text}");
        assert!(text.contains("off under the current policy"), "{text}");
        assert!(text.contains("model=exact (code-model)"), "{text}");
        assert!(
            text.contains("default (null; omit native effort)"),
            "{text}"
        );
        assert!(text.contains("/coding-role release-notes TASK"), "{text}");
        assert!(text.contains("F3 preview"), "{text}");
        assert!(text.contains("Enter insert /skill"), "{text}");
        assert!(
            text.contains("Invalid Workspace Skill (same-name fallback blocked): broken"),
            "{text}"
        );
        assert!(text.contains("Catalog truncated"), "{text}");
        assert!(text.contains("invalid frontmatter"), "{text}");
        assert_eq!(terminal.get_cursor_position().unwrap().y, 4);
    }

    #[test]
    fn skills_overlay_explains_manual_only_and_policy_restrictions() {
        for (policy, expected) in [
            (
                "agents",
                "manual-only (disable-model-invocation); explicit use is available",
            ),
            (
                "disabled",
                "manual-only (disable-model-invocation); off under the current policy",
            ),
        ] {
            let snapshot = super::super::skills::SkillsSnapshot {
                skills: vec![super::super::skills::SkillEntry {
                    name: "manual-review".to_owned(),
                    description: "review when selected".to_owned(),
                    source: codepursuit_extensions::SkillSource::Workspace,
                    path: ".agents/skills/manual-review/SKILL.md".to_owned(),
                    local_path: "/workspace/.agents/skills/manual-review/SKILL.md".to_owned(),
                    automatic_enabled: false,
                    disable_model_invocation: true,
                    invocation_note: None,
                    shadows_personal: false,
                    coding: None,
                }],
                selected: 0,
                query: String::new(),
                issues: Vec::new(),
                truncated: false,
                shadowed_names: Vec::new(),
                policy: policy.to_owned(),
            };
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
            terminal
                .draw(|frame| render_skills(frame, frame.area(), &snapshot))
                .unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(text.contains("manual-review"), "{text}");
            assert!(text.contains("[manual]"), "{text}");
            assert!(text.contains(expected), "{text}");
            assert!(text.contains("Enter insert /skill"), "{text}");
        }
    }

    #[test]
    fn narrow_skills_list_keeps_selected_name_visible_without_wrapping_descriptions() {
        let snapshot = super::super::skills::SkillsSnapshot {
            skills: vec![
                super::super::skills::SkillEntry {
                    name: "first".to_owned(),
                    description: "a very long description ".repeat(40),
                    source: codepursuit_extensions::SkillSource::Workspace,
                    path: ".agents/skills/first/SKILL.md".to_owned(),
                    local_path: "/workspace/.agents/skills/first/SKILL.md".to_owned(),
                    automatic_enabled: true,
                    disable_model_invocation: false,
                    invocation_note: None,
                    shadows_personal: false,
                    coding: None,
                },
                super::super::skills::SkillEntry {
                    name: "selected".to_owned(),
                    description: "selected workflow".to_owned(),
                    source: codepursuit_extensions::SkillSource::Workspace,
                    path: ".agents/skills/selected/SKILL.md".to_owned(),
                    local_path: "/workspace/.agents/skills/selected/SKILL.md".to_owned(),
                    automatic_enabled: true,
                    disable_model_invocation: false,
                    invocation_note: None,
                    shadows_personal: false,
                    coding: None,
                },
            ],
            selected: 1,
            query: String::new(),
            issues: Vec::new(),
            truncated: false,
            shadowed_names: Vec::new(),
            policy: "agents".to_owned(),
        };
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(52, 8)).unwrap();
        terminal
            .draw(|frame| render_skills(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("selected"), "{text}");
    }

    #[test]
    fn comparison_owns_the_screen_and_returns_the_composer_cursor() {
        let mut snapshot = crate::tui::tests::adapter(&[]).render_snapshot();
        snapshot.input = Arc::new("keep my draft".to_owned());
        snapshot.composer_draft_status = Some("Composer draft saved");
        for (width, height) in [(80, 24), (40, 10), (148, 36)] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            let mut renderer = Renderer::default();
            terminal
                .draw(|frame| renderer.render(frame, &snapshot))
                .unwrap();
            let before = terminal.backend().buffer().clone();
            let draft_cursor = terminal.get_cursor_position().unwrap();
            snapshot.service_status_title = Some("Verification file comparison".to_owned());
            snapshot.service_status = Some(Arc::new(vec!["version changed".to_owned()]));
            terminal
                .draw(|frame| renderer.render(frame, &snapshot))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let text = buffer.content.iter().map(Cell::symbol).collect::<String>();
            assert_eq!(text.matches('┌').count(), 1, "{text}");
            assert!(
                text.contains("Esc close") && !text.contains("draft"),
                "{text}"
            );
            assert!(terminal.backend().cursor_visible());
            let focus = terminal.get_cursor_position().unwrap();
            let line = (0.."version changed".len() as u16)
                .map(|i| terminal.backend().buffer()[(focus.x + i, focus.y)].symbol())
                .collect::<String>();
            assert_eq!(line, "version changed");
            snapshot.service_status = None;
            snapshot.service_status_title = None;
            terminal
                .draw(|frame| renderer.render(frame, &snapshot))
                .unwrap();
            assert_eq!(terminal.backend().buffer(), &before);
            assert_eq!(terminal.get_cursor_position().unwrap(), draft_cursor);
            assert!(terminal.backend().cursor_visible());
        }
    }

    #[test]
    fn border_only_composer_cannot_display_dictation_text() {
        let mut hit = ComposerHit {
            area: Rect::new(1, 3, 78, 0),
            input: Arc::default(),
            scroll: 1,
            prefix_rows: 0,
        };
        assert!(!hit.text_visible());
        hit.area.height = 1;
        hit.scroll = 0;
        hit.prefix_rows = 1;
        assert!(!hit.text_visible());
        hit.scroll = 1;
        assert!(hit.text_visible());
        hit.area.width = 2;
        assert!(!hit.text_visible());
    }

    #[test]
    fn empty_saved_composer_keeps_help_and_hides_only_the_saved_status() {
        let mut snapshot = crate::tui::tests::adapter(&[]).render_snapshot();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 1)).unwrap();
        for (status, visible) in [
            ("Composer draft saved", false),
            ("Composer draft pending", true),
            ("Composer draft unsaved", true),
            ("Composer draft unknown", true),
        ] {
            snapshot.composer_draft_status = Some(status);
            terminal
                .draw(|frame| render_footer(frame, frame.area(), &snapshot, None, false, false))
                .unwrap();
            let row = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(Cell::symbol)
                .collect::<String>();
            assert_eq!(row.contains(status), visible, "{row}");
            assert!(row.contains("?"), "{row}");
        }
    }

    #[test]
    fn narrow_footer_keeps_the_current_keyboard_actions_in_terminal_foreground() {
        let mut snapshot = crate::tui::tests::adapter(&[]).render_snapshot();
        snapshot.composer_draft_status = Some("Composer draft pending");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 1)).unwrap();
        for (menu, keys) in [
            (true, ["↑↓", "Tab/Enter", "Esc"]),
            (false, ["F6", "F7", "Esc"]),
        ] {
            snapshot.expandable_focus = (!menu).then_some(42);
            terminal
                .draw(|frame| render_footer(frame, frame.area(), &snapshot, None, menu, menu))
                .unwrap();
            let cells = &terminal.backend().buffer().content;
            let row = cells.iter().map(Cell::symbol).collect::<String>();
            for key in keys {
                assert!(row.contains(key), "{key} missing in {row}");
            }
            assert!(
                cells
                    .iter()
                    .all(|c| c.fg == Color::Reset && !c.modifier.contains(Modifier::DIM))
            );
        }
    }

    #[test]
    fn mcp_overlay_renders_the_catalog_and_scroll_controls() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        snapshot.service_status = Some(Arc::new(vec![
            "Configured MCP servers".to_owned(),
            "server project: loaded".to_owned(),
            "  tool mcp.project.inspect".to_owned(),
            "Loading failures: none".to_owned(),
        ]));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20)).unwrap();
        terminal
            .draw(|frame| render_service_status(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Tool services"), "{text}");
        assert!(text.contains("server project: loaded"), "{text}");
        assert!(text.contains("mcp.project.inspect"), "{text}");
        assert!(text.contains("Loading failures: none"), "{text}");
        assert!(text.contains("Esc close"), "{text}");
    }

    #[test]
    fn mcp_overlay_can_reach_the_tail_of_a_wrapped_status_line() {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        snapshot.service_status = Some(Arc::new(vec![format!(
            "{}TAIL",
            "a long MCP diagnostic ".repeat(32)
        )]));
        snapshot.service_status_scroll = u16::MAX;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(36, 8)).unwrap();
        terminal
            .draw(|frame| render_service_status(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("TAIL"), "{text}");
    }
}
