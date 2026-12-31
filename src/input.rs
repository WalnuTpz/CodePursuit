pub(crate) mod autosave;
pub(crate) mod image;
mod image_dimensions;
pub(crate) use image_dimensions::encoded_image_size;
pub(crate) mod image_transform;

use codepursuit_core::{
    CasSensitivity, ContextError, InputAttachment, InputAttachmentLineRange, InputAttachmentPath,
    InputAttachmentSelection, InputImageOrigin, MAX_CONTEXT_FRAGMENT_BYTES,
    MAX_CONTEXT_IMAGE_BYTES, MAX_INPUT_IMAGE_BYTES, Sha256Digest, UserInput,
};
use codepursuit_extensions::{LoadedSkill, SkillSource, load_merged_skill};
use codepursuit_platform::ManagedWorkspace;
pub(crate) use codepursuit_storage::RecoveryEditSnapshot;
use codepursuit_storage::{
    LocalInputMaterial, MAX_INPUT_MATERIAL_BYTES, MutationBlobInput, RecoveredInput,
    SessionInputDraft, SqliteRuntimeJournal,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::ops::Range;
use std::path::Path;
use std::process::Command;

use crate::{SessionRuntime, SessionRuntimeError};

const MAX_FOLLOW_UP_QUEUE_ATTACHMENT_BYTES: usize = 8 * 1024 * 1024;

/// The terminal language is local to this process. It is never a model setting.
pub(crate) fn chinese_ui() -> bool {
    static CHINESE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CHINESE.get_or_init(|| std::env::var_os("CODEPURSUIT_UI_LANGUAGE").is_some_and(|s| s == "zh"))
}

pub(crate) fn ui_text(default: &'static str, zh: &'static str) -> &'static str {
    if chinese_ui() { zh } else { default }
}

/// A narrow terminal should show a valid example before the reply-language
/// explanation. Preserve diagnostics from other model settings and menu loads.
pub(crate) fn model_command_error(input: &str, error: String) -> String {
    let mut words = input.split_whitespace();
    if chinese_ui() && words.next() == Some("/language") && words.next().is_some() {
        "未知回复语言。用 /language zh 或 /language en。界面语言不变。".to_owned()
    } else {
        error
    }
}

/// The guide is local. Its language is independent of the saved reply preference.
pub(crate) fn quick_help(input: &str) -> Option<(&'static str, &'static str)> {
    let ("/help", language) = input.split_once(char::is_whitespace)? else {
        return None;
    };
    match language.trim() {
        "zh" => Some((
            "快速上手",
            "发送与换行
输入任务，按 Enter 发送。例如“找出金额显示错误的原因”。
全屏界面按 Ctrl+J 换行。
行式 CLI 每行单独提交。用 /attach notes.txt 添加多行材料。
/attach-lines 2:4 notes.txt 选第 2 至 4 行。/attach 核对待发内容。
工具还可另读项目文件。用 /language zh 指定中文回复，/language auto 跟随提问。
界面提示用 CODEPURSUIT_UI_LANGUAGE=zh 开启，回复语言单独设置。

停止与继续
/tasks 查看任务和 ID。全屏用 ←/→ 切换进程，按 s 看错误日志，Esc 返回。
行式 CLI 用 /tasks output ID stderr 读错误日志。
核对 ID 后用 /tasks stop ID 单独停止。/tasks 确认结果。
/interrupt 会中断本轮并停止本会话全部受监督任务。
/changes 查看改动，/status 核对设置。
/new 新建会话，/resume 继续旧会话。
/exit 保存草稿并退出，同时停止本会话受监督的后台任务。

回答问题与审批
待答时输入答案并按 Enter。审批时全屏按 F2，行式 CLI 输入 /approval。
核对范围后再决定。终端响铃 tui_notifications 默认关闭。
开启后只发响铃信号，是否发声由终端决定。",
        )),
        "en" => Some((
            "Quick start",
            "Send a task
Try “Find the amount display error” and press Enter to send.
In the TUI, use Ctrl+J for a new line.
The CLI sends one line at a time. Use /attach PATH for multiline material.
/attach-lines 2:4 notes.txt selects lines 2 to 4. Check /attach before sending.
Tools can also read project files. Check settings with /status.
/language en sets English replies. /language auto follows your question.
CODEPURSUIT_UI_LANGUAGE=zh changes terminal prompts separately.

Stop and resume
/tasks lists tasks and IDs. In the TUI, use ←/→ to switch processes,
s for stderr and Esc to return. In the CLI, use /tasks output ID stderr.
Check the ID. Use /tasks stop ID to stop one task and /tasks to verify.
/interrupt stops this turn and all supervised tasks in this session.
/changes shows edits. /new starts a session. /resume reopens one.
/exit saves drafts, stops supervised tasks and quits.

Questions and approvals
Type your answer and press Enter. For approvals, check the scope first.
Use F2 in the TUI or /approval in the CLI.
tui_notifications is off by default. Your terminal controls the bell.",
        )),
        "" => None,
        _ => Some((
            "Quick start · 快速上手",
            "/help zh  中文
/help en  English
/help     All commands · 完整帮助",
        )),
    }
}

pub(crate) fn search_query(input: &str) -> Option<&str> {
    let tail = input.trim_start().strip_prefix("/search")?;
    (tail.is_empty() || tail.starts_with(char::is_whitespace)).then(|| tail.trim_start())
}

/// Remove only the command and one separator; the remaining answer is literal.
pub(crate) fn answer_command(input: &str) -> Option<Result<&str, &'static str>> {
    let input = input.trim_start();
    if input == "/answer" {
        return Some(Err("Usage: /answer TEXT"));
    }
    input.strip_prefix("/answer ").map(|answer| {
        if answer.is_empty() {
            Err("Usage: /answer TEXT")
        } else {
            Ok(answer)
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InteractiveInputSnapshot {
    pub(crate) composer: SessionInputDraft,
    pub(crate) recovery_edit: Option<RecoveryEditSnapshot>,
    pub(crate) unsubmitted: Option<codepursuit_storage::RecoveredInput>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DraftCommand {
    List,
    Show(String),
    Edit(String),
    Save,
    Cancel,
    Delete(String),
    Send(String),
    Check(String),
    Clear,
}

/// Parse the shared interactive draft commands. Item names are resolved by the
/// Session, so a displayed short ID can only select one unambiguous item.
pub(crate) fn draft_command(input: &str) -> Option<Result<DraftCommand, &'static str>> {
    let mut words = input.split_whitespace();
    if words.next()? != "/draft" {
        return None;
    }
    let command = match (words.next(), words.next(), words.next()) {
        (None | Some("list"), None, None) => DraftCommand::List,
        (Some("show"), Some(id), None) => DraftCommand::Show(id.to_owned()),
        (Some("edit"), Some(id), None) => DraftCommand::Edit(id.to_owned()),
        (Some("save"), None, None) => DraftCommand::Save,
        (Some("cancel"), None, None) => DraftCommand::Cancel,
        (Some("delete"), Some(id), None) => DraftCommand::Delete(id.to_owned()),
        (Some("send"), Some(id), None) => DraftCommand::Send(id.to_owned()),
        (Some("check"), Some(id), None) => DraftCommand::Check(id.to_owned()),
        (Some("clear"), None, None) => DraftCommand::Clear,
        _ => {
            return Some(Err(
                "Usage: /draft [list | show ID | edit ID | save | cancel | delete ID | send ID | check ID | clear]",
            ));
        }
    };
    Some(Ok(command))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaterialRange {
    Lines(InputAttachmentLineRange),
    Bytes { start: u32, end: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MaterialCommand {
    List,
    Add(String),
    Show(String),
    Select {
        id: String,
        range: Option<MaterialRange>,
    },
    Replace {
        id: String,
        index: usize,
        range: MaterialRange,
    },
    Unselect {
        id: String,
        index: usize,
    },
    Delete(String),
}

/// Byte ranges are zero-based and half-open; line ranges are one-based and inclusive.
pub(crate) fn material_command(input: &str) -> Option<Result<MaterialCommand, String>> {
    let (command, arguments) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
    if command != "/material" {
        return None;
    }
    let arguments = arguments.trim();
    if arguments.is_empty() || arguments == "list" {
        return Some(Ok(MaterialCommand::List));
    }
    let (action, rest) = arguments
        .split_once(char::is_whitespace)
        .unwrap_or((arguments, ""));
    let rest = rest.trim();
    let usage = "Usage: /material [list | add PATH | show ID | select ID RANGE | select ID none | replace ID INDEX RANGE | unselect ID INDEX | delete ID]";
    Some(match action {
        "add" if !rest.is_empty() => Ok(MaterialCommand::Add(rest.to_owned())),
        "show" | "delete" if !rest.is_empty() && !rest.contains(char::is_whitespace) => {
            if action == "show" {
                Ok(MaterialCommand::Show(rest.to_owned()))
            } else {
                Ok(MaterialCommand::Delete(rest.to_owned()))
            }
        }
        "select" => {
            let mut words = rest.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some(id), Some(range), None) => {
                    parse_material_range(range).map(|range| MaterialCommand::Select {
                        id: id.to_owned(),
                        range,
                    })
                }
                _ => Err(usage.to_owned()),
            }
        }
        "replace" => {
            let mut words = rest.split_whitespace();
            match (words.next(), words.next(), words.next(), words.next()) {
                (Some(id), Some(index), Some(range), None) => {
                    parse_material_index(index).and_then(|index| {
                        let range = parse_material_range(range)?.ok_or_else(|| {
                            "replacement requires a line or byte range".to_owned()
                        })?;
                        Ok(MaterialCommand::Replace {
                            id: id.to_owned(),
                            index,
                            range,
                        })
                    })
                }
                _ => Err(usage.to_owned()),
            }
        }
        "unselect" => {
            let mut words = rest.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some(id), Some(index), None) => {
                    parse_material_index(index).map(|index| MaterialCommand::Unselect {
                        id: id.to_owned(),
                        index,
                    })
                }
                _ => Err(usage.to_owned()),
            }
        }
        _ => Err(usage.to_owned()),
    })
}

fn parse_material_index(value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .ok()
        .filter(|index| *index > 0)
        .ok_or_else(|| "material selection index must be a positive integer".to_owned())
}

pub(crate) fn indexed_material_selections(
    attachments: &[InputAttachmentSelection],
) -> impl Iterator<Item = (usize, usize, &InputAttachmentSelection)> {
    let mut counts = BTreeMap::<&str, usize>::new();
    attachments
        .iter()
        .enumerate()
        .filter_map(move |(position, selection)| {
            selection.material_source()?;
            let id = selection.path().material_id()?;
            let index = counts.entry(id).or_default();
            *index += 1;
            Some((position, *index, selection))
        })
}

pub(crate) fn material_selection_range_label(
    selection: &InputAttachmentSelection,
    materials: &[LocalInputMaterial],
) -> String {
    let (source_blob, range) = selection
        .material_source()
        .expect("material selection has a source");
    let id = selection
        .path()
        .material_id()
        .expect("material selection has an ID");
    let label = match materials.iter().find(|material| material.material_id == id) {
        Some(material) if &material.source_blob == source_blob => "bytes",
        Some(_) => "captured bytes",
        None => "source bytes",
    };
    format!("[{label} {}..{}]", range.start, range.end)
}

/// Describe the active selections only when the user explicitly asks for them.
pub(crate) fn attachment_summary(
    runtime: &SessionRuntime,
    selections: &[InputAttachmentSelection],
) -> Vec<String> {
    if selections.is_empty() {
        return vec!["No attachments selected.".to_owned()];
    }

    let mut lines = Vec::new();
    let materials = if selections
        .iter()
        .any(|item| item.material_source().is_some())
    {
        match runtime.input_materials() {
            Ok(materials) => materials,
            Err(error) => {
                lines.push(format!("Material metadata unavailable: {error}"));
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let workspace = runtime.workspace_handle();
    for (index, selection) in selections.iter().enumerate() {
        if let Some((result, origin)) = selection.fixed_image_source() {
            lines.push(format!("{}. {}", index + 1, selection.path().as_str()));
            lines.push(format!(
                "   Fixed image: {}×{} px · {} bytes · {}",
                origin.result_width,
                origin.result_height,
                result.size_bytes(),
                result.media_type()
            ));
            lines.push(format!(
                "   Transformation: {}",
                image::transform_label(origin)
            ));
            lines.push(format!(
                "   Retained original: {}×{} px · {} bytes · SHA256 {}",
                origin.original_width,
                origin.original_height,
                origin.original_blob.size_bytes(),
                origin.original_blob.digest().to_lower_hex()
            ));
            lines.push(format!(
                "   Result SHA256: {}",
                result.digest().to_lower_hex()
            ));
            lines.push(format!(
                "   Model images: {} · Image tokens: unknown",
                crate::model_settings::image_input_support_label(
                    crate::model_settings::anthropic_image_input_support(runtime)
                )
            ));
        } else if let Some((source, range)) = selection.material_source() {
            lines.push(format!(
                "{}. {} {}",
                index + 1,
                selection.path().as_str(),
                material_selection_range_label(selection, &materials)
            ));
            lines.push(format!(
                "   Saved material source · {} selected bytes · text/plain",
                range.end - range.start
            ));
            lines.push(format!(
                "   Source SHA256: {}",
                source.digest().to_lower_hex()
            ));
        } else if let Some(range) = selection.line_range() {
            lines.push(format!("{}. {}", index + 1, selection.display_label()));
            let expected = selection
                .expected_digest()
                .expect("line selection has its original preview digest");
            match preview_attachment_lines(workspace.as_ref(), selection.path(), range) {
                Ok(preview) => {
                    let status = if &preview.digest == expected {
                        "matches original preview"
                    } else {
                        "STALE: selected lines changed; run /attach-lines again before send or queue"
                    };
                    lines.push(format!(
                        "   Current selection: {} bytes · text/plain · {status}",
                        preview.bytes.len()
                    ));
                    if &preview.digest != expected {
                        lines.push(format!(
                            "   Current selection SHA256: {}",
                            preview.digest.to_lower_hex()
                        ));
                    }
                }
                Err(error) => lines.push(format!("   Current preview unavailable: {error}")),
            }
            lines.push(format!(
                "   Original preview SHA256: {} (fixed selection)",
                expected.to_lower_hex()
            ));
        } else {
            lines.push(format!("{}. {}", index + 1, selection.path().as_str()));
            match read_attachment_source(workspace.as_ref(), selection.path()) {
                Ok(bytes) => {
                    let digest = Sha256Digest::from_bytes(Sha256::digest(&bytes).into());
                    match media_type(selection.path(), &bytes) {
                        Ok(media) => {
                            lines.push(format!(
                                "   Current preview: {} bytes · {media}",
                                bytes.len()
                            ));
                            if media == "text/plain" && bytes.len() > MAX_CONTEXT_FRAGMENT_BYTES {
                                lines.push(format!(
                                    "   Text exceeds the {MAX_CONTEXT_FRAGMENT_BYTES}-byte attachment capture limit."
                                ));
                            } else if media != "text/plain" {
                                lines.push(format!(
                                    "   Image: original bytes, no conversion · Model images: {}",
                                    crate::model_settings::image_input_support_label(
                                        crate::model_settings::anthropic_image_input_support(
                                            runtime
                                        )
                                    )
                                ));
                                let size = match encoded_image_size(media, &bytes) {
                                    Some((width, height)) => format!("{width}×{height} px"),
                                    None => "unknown".to_owned(),
                                };
                                lines.push(format!("   Encoded image size: {size}"));
                                lines.push("   Image tokens: unknown".to_owned());
                            }
                        }
                        Err(error) => {
                            lines.push(format!("   Current preview: {} bytes", bytes.len()));
                            lines.push(format!("   Media unavailable: {error}"));
                        }
                    }
                    lines.push(format!("   Preview SHA256: {}", digest.to_lower_hex()));
                    lines.push("   Captured on send or queue.".to_owned());
                }
                Err(error) => lines.push(format!("   Current preview unavailable: {error}")),
            }
        }
    }
    lines
}

fn parse_material_range(value: &str) -> Result<Option<MaterialRange>, String> {
    if value == "none" {
        return Ok(None);
    }
    if let Some(bytes) = value.strip_prefix("bytes:") {
        let Some((start, end)) = bytes.split_once(':') else {
            return Err("use bytes:START:END with a zero-based, half-open byte range".to_owned());
        };
        let start = start
            .parse::<u32>()
            .map_err(|_| "byte range start must be a nonnegative integer".to_owned())?;
        let end = end
            .parse::<u32>()
            .map_err(|_| "byte range end must be a nonnegative integer".to_owned())?;
        if start >= end {
            return Err("byte range must be nonempty and end after its start".to_owned());
        }
        return Ok(Some(MaterialRange::Bytes { start, end }));
    }
    parse_attachment_line_range(value)
        .map(MaterialRange::Lines)
        .map(Some)
        .map_err(|_| "use START:END with one-based inclusive line numbers".to_owned())
}

/// Parse an explicitly selected CLI file path. Shell quoting has already been
/// removed from argv; interactive commands decode their quoting separately.
pub fn parse_attachment_path(path: &str) -> Result<InputAttachmentPath, String> {
    if path.starts_with("material:") {
        return Err("material labels are not file paths; use /material select".to_owned());
    }
    let path = if is_windows_path(path) {
        let output = Command::new("wslpath")
            .args(["-u", "--", path])
            .output()
            .map_err(|error| {
                format!(
                    "cannot translate Windows path with wslpath: {error}; use a Linux absolute path"
                )
            })?;
        if !output.status.success() {
            return Err(format!(
                "wslpath could not translate this path: {}; use a Linux absolute path",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        String::from_utf8(output.stdout)
            .map_err(|_| "wslpath returned a non-UTF-8 path".to_owned())?
            .trim_end_matches('\n')
            .to_owned()
    } else if let Some(relative) = path.strip_prefix("~/") {
        let home = std::env::var("HOME")
            .map_err(|_| "HOME is unavailable; use an absolute attachment path".to_owned())?;
        format!("{home}/{relative}")
    } else {
        path.to_owned()
    };
    InputAttachmentPath::new(path).map_err(|error| error.to_string())
}

fn is_windows_path(path: &str) -> bool {
    path.starts_with("\\\\") || is_windows_drive_path(path)
}

fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

pub(crate) fn interactive_attachment_path(raw: &str) -> Result<InputAttachmentPath, String> {
    let raw = raw.trim();
    // Explorer supplies quoted Windows paths whose backslashes are separators,
    // not POSIX escapes. Decode that form before using the shell lexer.
    let unquoted = raw
        .strip_prefix('"')
        .and_then(|path| path.strip_suffix('"'))
        .or_else(|| {
            raw.strip_prefix('\'')
                .and_then(|path| path.strip_suffix('\''))
        })
        .unwrap_or(raw);
    if is_windows_path(unquoted) {
        return parse_attachment_path(unquoted);
    }
    if raw.starts_with(['\'', '"']) || raw.contains('\\') {
        let words = shlex::split(raw)
            .ok_or_else(|| "unclosed quote or escape in attachment path".to_owned())?;
        let [path] = words.as_slice() else {
            return Err(
                "attach one file at a time; quote or escape paths containing spaces".to_owned(),
            );
        };
        parse_attachment_path(path)
    } else {
        // Retain the ordinary unquoted path-with-spaces command form.
        parse_attachment_path(raw)
    }
}

/// Recognize a single explicit local image path supplied as a terminal paste.
/// This only parses the path; reading or validating the file belongs to the
/// existing attachment capture step when a Turn starts.
pub(crate) fn pasted_image_attachment_path(raw: &str) -> Option<InputAttachmentPath> {
    if raw.is_empty() || raw.chars().any(char::is_control) || raw.contains("://") {
        return None;
    }
    let raw = raw.trim();

    let path_text =
        if let Some(path) = outer_quoted_path(raw).filter(|path| is_windows_drive_path(path)) {
            path.to_owned()
        } else if is_windows_drive_path(raw) {
            raw.to_owned()
        } else {
            let words = shlex::split(raw)?;
            let [path] = words.as_slice() else {
                return None;
            };
            path.clone()
        };
    if !(path_text.starts_with('/')
        || path_text.starts_with("~/")
        || is_windows_drive_path(&path_text))
        || contains_embedded_absolute_path(&path_text)
        || !has_image_extension(&path_text)
    {
        return None;
    }

    let path = interactive_attachment_path(raw).ok()?;
    has_image_extension(path.as_str()).then_some(path)
}

fn outer_quoted_path(raw: &str) -> Option<&str> {
    let quote = raw.as_bytes().first().copied()?;
    if !matches!(quote, b'\'' | b'"') || raw.as_bytes().last().copied() != Some(quote) {
        return None;
    }
    let contents = raw.get(1..raw.len().checked_sub(1)?)?;
    (!contents.contains(char::from(quote))).then_some(contents)
}

fn contains_embedded_absolute_path(path: &str) -> bool {
    path.char_indices().any(|(index, character)| {
        if character.is_whitespace() {
            let remainder = path[index + character.len_utf8()..].trim_start();
            remainder.starts_with('/') || is_windows_drive_path(remainder)
        } else {
            false
        }
    })
}

fn has_image_extension(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["png", "jpg", "jpeg", "webp"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

pub(crate) enum AttachmentCommand {
    List,
    Attach(String),
    AttachLines { range: String, path: String },
    Detach(String),
}

pub(crate) fn attachment_command(input: &str) -> Option<AttachmentCommand> {
    if input == "/attach" {
        return Some(AttachmentCommand::List);
    }
    if input == "/detach" {
        return Some(AttachmentCommand::Detach(String::new()));
    }
    if let Some(path) = input.strip_prefix("/attach ") {
        return Some(AttachmentCommand::Attach(path.to_owned()));
    }
    if input == "/attach-lines" {
        return Some(AttachmentCommand::AttachLines {
            range: String::new(),
            path: String::new(),
        });
    }
    if let Some(arguments) = input.strip_prefix("/attach-lines ") {
        let (range, path) = arguments
            .split_once(char::is_whitespace)
            .unwrap_or((arguments, ""));
        return Some(AttachmentCommand::AttachLines {
            range: range.to_owned(),
            path: path.trim_start().to_owned(),
        });
    }
    input
        .strip_prefix("/detach ")
        .map(|path| AttachmentCommand::Detach(path.to_owned()))
}

pub(crate) fn parse_attachment_line_range(value: &str) -> Result<InputAttachmentLineRange, String> {
    let Some((start, end)) = value.split_once(':') else {
        return Err(
            "use /attach-lines <start>:<end> <path> with 1-based inclusive line numbers".to_owned(),
        );
    };
    let start = start
        .parse::<u32>()
        .map_err(|_| "line range start must be a positive integer".to_owned())?;
    let end = end
        .parse::<u32>()
        .map_err(|_| "line range end must be an integer".to_owned())?;
    InputAttachmentLineRange::new(start, end)
        .ok_or_else(|| "line range must start above zero and end at or after its start".to_owned())
}

pub(crate) fn capture_input(
    workspace: &ManagedWorkspace,
    personal: Option<&ManagedWorkspace>,
    personal_only: bool,
    journal: &mut SqliteRuntimeJournal,
    cas_root: &Path,
    text: String,
    paths: Vec<InputAttachmentSelection>,
) -> Result<UserInput, SessionRuntimeError> {
    capture_input_inner(
        workspace,
        personal,
        personal_only,
        journal,
        cas_root,
        text,
        paths,
        false,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn capture_reserved_input(
    workspace: &ManagedWorkspace,
    personal: Option<&ManagedWorkspace>,
    personal_only: bool,
    journal: &mut SqliteRuntimeJournal,
    cas_root: &Path,
    text: String,
    paths: Vec<InputAttachmentSelection>,
    recovery: &RecoveredInput,
) -> Result<UserInput, SessionRuntimeError> {
    capture_input_inner(
        workspace,
        personal,
        personal_only,
        journal,
        cas_root,
        text,
        paths,
        false,
        Some(recovery),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn capture_follow_up_input(
    workspace: &ManagedWorkspace,
    personal: Option<&ManagedWorkspace>,
    personal_only: bool,
    journal: &mut SqliteRuntimeJournal,
    cas_root: &Path,
    text: String,
    paths: Vec<InputAttachmentSelection>,
    recovery: Option<&RecoveredInput>,
) -> Result<UserInput, SessionRuntimeError> {
    capture_input_inner(
        workspace,
        personal,
        personal_only,
        journal,
        cas_root,
        text,
        paths,
        true,
        recovery,
    )
}

#[allow(clippy::too_many_arguments)]
fn capture_input_inner(
    workspace: &ManagedWorkspace,
    personal: Option<&ManagedWorkspace>,
    personal_only: bool,
    journal: &mut SqliteRuntimeJournal,
    cas_root: &Path,
    text: String,
    mut paths: Vec<InputAttachmentSelection>,
    queued: bool,
    recovery: Option<&RecoveredInput>,
) -> Result<UserInput, SessionRuntimeError> {
    if text.len() > MAX_CONTEXT_FRAGMENT_BYTES {
        return Err(ContextError::FragmentTooLarge {
            observed: text.len(),
            maximum: MAX_CONTEXT_FRAGMENT_BYTES,
        }
        .into());
    }
    let selections = paths.clone();
    let is_coding_role = selected_coding_role(&text)?.is_some();
    let skill = selected_instruction_skill(&text)?
        .map(|name| {
            if personal_only {
                personal
                    .map(|root| codepursuit_extensions::load_personal_skill(root, name))
                    .unwrap_or_else(|| {
                        Err(codepursuit_extensions::ExtensionLoadError::SkillNotFound {
                            name: name.to_owned(),
                        })
                    })
            } else {
                load_merged_skill(workspace, personal, name)
            }
        })
        .transpose()
        .map_err(|error| SessionRuntimeError::SkillInput(error.to_string()))?;
    if let Some(skill) = &skill {
        if is_coding_role && skill.descriptor.coding.is_none() {
            return Err(SessionRuntimeError::SkillInput(format!(
                "Skill {:?} has no coding role definition",
                skill.descriptor.name
            )));
        }
        // The Skill replaces explicit selections of its file. Check each preview
        // against the same loaded bytes before dropping those duplicates.
        for selection in paths
            .iter()
            .filter(|item| path_is_skill(item.path(), skill))
        {
            if let Some(expected) = selection.expected_digest() {
                let source = skill.text.as_bytes();
                let lines = selection
                    .line_range()
                    .map(|range| select_complete_lines(selection.path(), source, range))
                    .transpose()?;
                let bytes = lines.as_deref().unwrap_or(source);
                let digest = Sha256Digest::from_bytes(Sha256::digest(bytes).into());
                check_preview_digest(selection.path(), selection.line_range(), expected, &digest)?;
            }
        }
        paths.retain(|selection| !path_is_skill(selection.path(), skill));
        let path = match skill.descriptor.source {
            SkillSource::Workspace => skill.descriptor.path.clone().into(),
            SkillSource::Personal => {
                InputAttachmentPath::new(format!("personal:{}", skill.descriptor.path.as_str()))?
            }
        };
        paths.insert(0, InputAttachmentSelection::whole_file(path));
    }
    let mut files = Vec::with_capacity(paths.len());
    let mut image_bytes = 0;
    let mut captured_bytes = 0usize;
    let mut append = |path: InputAttachmentPath,
                      line_range: Option<InputAttachmentLineRange>,
                      expected_digest: Option<&Sha256Digest>,
                      bytes: Vec<u8>,
                      media_type: &str,
                      image_origin: Option<InputImageOrigin>|
     -> Result<(), SessionRuntimeError> {
        let size = bytes.len();
        if queued {
            captured_bytes = captured_bytes.saturating_add(size);
            if captured_bytes > MAX_FOLLOW_UP_QUEUE_ATTACHMENT_BYTES {
                return Err(
                    codepursuit_storage::SqliteJournalError::FollowUpQueueAttachmentBytesTooLarge {
                        maximum: MAX_FOLLOW_UP_QUEUE_ATTACHMENT_BYTES,
                    }
                    .into(),
                );
            }
        }
        let sensitivity = image_origin
            .as_ref()
            .map_or(CasSensitivity::Workspace, |origin| {
                origin.original_blob.sensitivity()
            });
        let input = MutationBlobInput::new(bytes, media_type, sensitivity)
            .expect("bounded input with a fixed MIME type is a valid CAS blob");
        let reference = input.reference();
        if let Some(expected) = expected_digest {
            check_preview_digest(&path, line_range, expected, reference.digest())?;
        }
        let attachment = match image_origin {
            Some(origin) => InputAttachment::new_fixed_image(path, reference, origin)?,
            None => InputAttachment::new_with_range(path, line_range, reference)?,
        };
        // Text attachments are admitted by the ContextCompiler after the
        // complete request payload and model budget are known.
        if media_type != "text/plain" {
            image_bytes += size;
        }
        if image_bytes > MAX_CONTEXT_IMAGE_BYTES {
            return Err(ContextError::ImageBudgetExceeded {
                required: image_bytes,
                available: MAX_CONTEXT_IMAGE_BYTES,
            }
            .into());
        }
        files.push((attachment, input));
        Ok(())
    };
    let mut used_material_paths = BTreeSet::new();
    let mut next_material_parts = BTreeMap::<String, u32>::new();
    for selection in paths {
        let path = selection.path();
        if let Some((result, origin)) = selection.fixed_image_source() {
            let bytes = journal.read_cas_blob(cas_root, result)?;
            append(
                path.clone(),
                None,
                None,
                bytes,
                result.media_type(),
                Some(origin.clone()),
            )?;
            continue;
        }
        if let Some((source_blob, range)) = selection.material_source() {
            let source = journal.read_cas_blob(cas_root, source_blob)?;
            let source = std::str::from_utf8(&source)
                .map_err(|_| attachment_error(path, "stored material is not UTF-8"))?;
            selection.validate_material_text(source)?;
            let material_id = path
                .material_id()
                .expect("material selection has a material path");
            for chunk in material_text_chunks(&source[range]) {
                let captured_path = if used_material_paths.insert(path.as_str().to_owned()) {
                    path.clone()
                } else {
                    let part = next_material_parts
                        .entry(material_id.to_owned())
                        .or_insert(1);
                    loop {
                        let candidate = InputAttachmentPath::material(material_id, *part)?;
                        *part += 1;
                        if used_material_paths.insert(candidate.as_str().to_owned()) {
                            break candidate;
                        }
                    }
                };
                append(
                    captured_path,
                    None,
                    None,
                    chunk.as_bytes().to_vec(),
                    "text/plain",
                    None,
                )?;
            }
            continue;
        }
        let bytes = if let Some(skill) = skill.as_ref().filter(|skill| path_is_skill(path, skill)) {
            skill.text.as_bytes().to_vec()
        } else {
            let source = read_attachment_source(workspace, path)?;
            match selection.line_range() {
                Some(range) => select_complete_lines(path, &source, range)?,
                None => source,
            }
        };
        let media_type = media_type(path, &bytes)?;
        append(
            path.clone(),
            selection.line_range(),
            selection.expected_digest(),
            bytes,
            media_type,
            None,
        )?;
    }
    let mut attachments = Vec::with_capacity(files.len());
    attachments.extend(files.iter().map(|(attachment, _)| attachment.clone()));
    if queued {
        journal.check_follow_up_queue_admission(&text, &selections, &attachments)?;
    }
    if let Some(recovery) = recovery {
        let mut bounded = recovery.clone();
        bounded.captured_attachments = attachments.clone();
        bounded.reason = Some("x".repeat(512));
        SqliteRuntimeJournal::validate_recovered_input(&bounded)?;
    }
    // Validate the whole submitted input before publishing any attachment. A
    // durable user entry is written only after these existing CAS barriers.
    if !files.is_empty() {
        journal.bind_cas_root(cas_root)?;
    }
    for (_, input) in files {
        journal.publish_input_attachment(cas_root, &input)?;
    }
    Ok(UserInput { text, attachments })
}

fn check_preview_digest(
    path: &InputAttachmentPath,
    line_range: Option<InputAttachmentLineRange>,
    expected: &Sha256Digest,
    actual: &Sha256Digest,
) -> Result<(), SessionRuntimeError> {
    if expected != actual {
        let detail = if line_range.is_some() {
            "selected lines changed since preview. Review the selection again before sending."
        } else {
            "file changed since preview. Review the file again before sending."
        };
        return Err(attachment_error(path, detail));
    }
    Ok(())
}

fn path_is_skill(path: &InputAttachmentPath, skill: &LoadedSkill) -> bool {
    match skill.descriptor.source {
        SkillSource::Workspace => path.workspace_path() == Some(&skill.descriptor.path),
        SkillSource::Personal => path.personal_path() == Some(skill.descriptor.path.as_str()),
    }
}

pub(crate) struct AttachmentLinesPreview {
    pub(crate) bytes: Vec<u8>,
    pub(crate) digest: Sha256Digest,
}

pub(crate) fn preview_attachment_lines(
    workspace: &ManagedWorkspace,
    path: &InputAttachmentPath,
    range: InputAttachmentLineRange,
) -> Result<AttachmentLinesPreview, SessionRuntimeError> {
    let source = read_attachment_source(workspace, path)?;
    let bytes = select_complete_lines(path, &source, range)?;
    let input = MutationBlobInput::new(bytes.clone(), "text/plain", CasSensitivity::Workspace)
        .expect("bounded UTF-8 selection with a fixed MIME type is a valid CAS blob");
    Ok(AttachmentLinesPreview {
        bytes,
        digest: input.reference().digest().clone(),
    })
}

fn read_attachment_source(
    workspace: &ManagedWorkspace,
    path: &InputAttachmentPath,
) -> Result<Vec<u8>, SessionRuntimeError> {
    read_source_bounded(workspace, path, MAX_INPUT_IMAGE_BYTES)
}

pub(crate) fn read_material_file(
    workspace: &ManagedWorkspace,
    path: &InputAttachmentPath,
) -> Result<String, SessionRuntimeError> {
    let bytes = read_source_bounded(workspace, path, MAX_INPUT_MATERIAL_BYTES)?;
    if bytes.contains(&0) {
        return Err(attachment_error(
            path,
            "materials must not contain NUL bytes",
        ));
    }
    String::from_utf8(bytes).map_err(|_| attachment_error(path, "materials require UTF-8 text"))
}

fn read_source_bounded(
    workspace: &ManagedWorkspace,
    path: &InputAttachmentPath,
    maximum: usize,
) -> Result<Vec<u8>, SessionRuntimeError> {
    if path.as_str().starts_with("material:") {
        return Err(attachment_error(path, "material labels are not file paths"));
    }
    if path.personal_path().is_some() {
        return Err(attachment_error(
            path,
            "personal Skill files can only be attached through /skill or /coding-role",
        ));
    }
    if let Some(relative) = path.workspace_path() {
        let file = workspace
            .read_bounded(relative, maximum)
            .map_err(|error| attachment_error(path, error.to_string()))?;
        if file.was_truncated() {
            return Err(attachment_error(
                path,
                format!("file exceeds {maximum} bytes; select a smaller file"),
            ));
        }
        Ok(file.bytes().to_vec())
    } else {
        read_local_file(path, maximum)
    }
}

fn select_complete_lines(
    path: &InputAttachmentPath,
    source: &[u8],
    range: InputAttachmentLineRange,
) -> Result<Vec<u8>, SessionRuntimeError> {
    if has_image_extension(path.as_str()) {
        return Err(attachment_error(
            path,
            "line selections require UTF-8 text; images use /attach",
        ));
    }
    if media_type(path, source)? != "text/plain" {
        return Err(attachment_error(
            path,
            "line selections require UTF-8 text; images use /attach",
        ));
    }
    let text = std::str::from_utf8(source)
        .map_err(|_| attachment_error(path, "line selections require UTF-8 text"))?;
    let selected_range =
        line_byte_range(text, range).map_err(|detail| attachment_error(path, detail))?;
    let selected = &source[selected_range];
    if selected.len() > MAX_CONTEXT_FRAGMENT_BYTES {
        return Err(attachment_error(
            path,
            format!(
                "selected lines are {} bytes; maximum is {MAX_CONTEXT_FRAGMENT_BYTES} bytes",
                selected.len()
            ),
        ));
    }
    Ok(selected.to_vec())
}

fn line_byte_range(source: &str, range: InputAttachmentLineRange) -> Result<Range<usize>, String> {
    let start = usize::try_from(range.start()).expect("u32 fits in usize");
    let end = usize::try_from(range.end()).expect("u32 fits in usize");
    let bytes = source.as_bytes();
    let line_count = if bytes.is_empty() {
        0
    } else {
        bytes.iter().filter(|&&byte| byte == b'\n').count() + usize::from(!bytes.ends_with(b"\n"))
    };
    if end > line_count {
        return Err(format!(
            "line range {}:{} is outside this file ({} lines)",
            range.start(),
            range.end(),
            line_count
        ));
    }
    let mut line_number = 1usize;
    let mut selected_start = None;
    let mut selected_end = None;
    for (offset, &byte) in bytes.iter().enumerate() {
        if line_number == start && selected_start.is_none() {
            selected_start = Some(offset);
        }
        if byte == b'\n' {
            if line_number == end {
                selected_end = Some(offset + 1);
                break;
            }
            line_number += 1;
        }
    }
    if selected_end.is_none()
        && !bytes.ends_with(b"\n")
        && line_number == end
        && selected_start.is_some()
    {
        selected_end = Some(bytes.len());
    }
    let (Some(selected_start), Some(selected_end)) = (selected_start, selected_end) else {
        unreachable!("the validated line range exists in the source")
    };
    Ok(selected_start..selected_end)
}

pub(crate) fn material_byte_range(
    source: &str,
    range: MaterialRange,
) -> Result<Range<usize>, String> {
    match range {
        MaterialRange::Lines(lines) => line_byte_range(source, lines),
        MaterialRange::Bytes { start, end } => {
            let start = usize::try_from(start).expect("u32 fits in usize");
            let end = usize::try_from(end).expect("u32 fits in usize");
            if start >= end || end > source.len() {
                return Err(format!(
                    "byte range {start}:{end} is outside this material ({} bytes) or empty",
                    source.len()
                ));
            }
            if !source.is_char_boundary(start) || !source.is_char_boundary(end) {
                return Err(
                    "byte range must start and end on UTF-8 character boundaries".to_owned(),
                );
            }
            Ok(start..end)
        }
    }
}

fn material_text_chunks(mut remaining: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if remaining.is_empty() {
            return None;
        }
        let mut end = remaining.len().min(MAX_CONTEXT_FRAGMENT_BYTES);
        while !remaining.is_char_boundary(end) {
            end -= 1;
        }
        let (chunk, rest) = remaining.split_at(end);
        remaining = rest;
        Some(chunk)
    })
}

pub(crate) fn selected_skill(text: &str) -> Result<Option<&str>, SessionRuntimeError> {
    selected_named_skill(text, "/skill")
}

pub(crate) fn selected_coding_role(text: &str) -> Result<Option<&str>, SessionRuntimeError> {
    selected_named_skill(text, "/coding-role")
}

pub(crate) fn selected_instruction_skill(text: &str) -> Result<Option<&str>, SessionRuntimeError> {
    match selected_skill(text)? {
        Some(name) => Ok(Some(name)),
        None => selected_coding_role(text),
    }
}

fn selected_named_skill<'a>(
    text: &'a str,
    expected_command: &str,
) -> Result<Option<&'a str>, SessionRuntimeError> {
    let text = text.trim_start();
    let (command, arguments) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    if command != expected_command {
        return Ok(None);
    }
    let (name, task) = arguments
        .trim_start()
        .split_once(char::is_whitespace)
        .unwrap_or((arguments.trim(), ""));
    if name.is_empty() || task.trim().is_empty() {
        return Err(SessionRuntimeError::SkillInput(format!(
            "use {expected_command} <name> <task>; /skills lists the Skills available in this Session"
        )));
    }
    Ok(Some(name))
}

fn read_local_file(
    path: &InputAttachmentPath,
    maximum: usize,
) -> Result<Vec<u8>, SessionRuntimeError> {
    use rustix::fs::{Mode, OFlags, open};

    // O_NONBLOCK keeps a mistakenly selected FIFO from hanging the Session owner.
    let fd = open(
        path.as_str(),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|error| attachment_error(path, error.to_string()))?;
    let file = File::from(fd);
    let metadata = file
        .metadata()
        .map_err(|error| attachment_error(path, error.to_string()))?;
    if !metadata.is_file() {
        return Err(attachment_error(
            path,
            "select a regular file, not a directory or special file",
        ));
    }
    let mut bytes = Vec::new();
    file.take((maximum + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| attachment_error(path, error.to_string()))?;
    if bytes.len() > maximum {
        return Err(attachment_error(
            path,
            format!("file exceeds {maximum} bytes; select a smaller file"),
        ));
    }
    Ok(bytes)
}

fn media_type(
    path: &InputAttachmentPath,
    bytes: &[u8],
) -> Result<&'static str, SessionRuntimeError> {
    if let Some(media_type) = preview_image_media_type(bytes) {
        return Ok(media_type);
    }
    // A PDF without binary streams can also pass the UTF-8 text check.
    if bytes.strip_prefix(b"%PDF-").is_some_and(|header| {
        matches!(header, [b'0'..=b'9', b'.', b'0'..=b'9', b'\r' | b'\n', ..])
            || path
                .as_str()
                .rsplit_once('.')
                .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("pdf"))
    }) {
        return Err(attachment_error(
            path,
            "PDF pages cannot be attached directly. Extract the required pages as UTF-8 text or render them as PNG, then attach the result with its page numbers.",
        ));
    }
    let image_extension = has_image_extension(path.as_str());
    if image_extension {
        return Err(attachment_error(
            path,
            "image contents do not match PNG, JPEG, or WebP",
        ));
    }
    if !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok() {
        return Ok("text/plain");
    }
    Err(attachment_error(
        path,
        "attach UTF-8 text or a PNG, JPEG, or WebP image; binary files are not supported",
    ))
}

pub(crate) fn preview_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

fn attachment_error(path: &InputAttachmentPath, detail: impl Into<String>) -> SessionRuntimeError {
    ContextError::Attachment {
        path: path.as_str().to_owned(),
        detail: detail.into(),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_protocol::{SessionId, WorkspaceId};
    use std::fs;

    #[test]
    fn material_commands_keep_paths_and_distinguish_line_and_byte_ranges() {
        assert_eq!(
            material_command("/material"),
            Some(Ok(MaterialCommand::List))
        );
        assert_eq!(
            material_command("/material add '/tmp/long note.txt'"),
            Some(Ok(MaterialCommand::Add("'/tmp/long note.txt'".to_owned())))
        );
        assert_eq!(
            material_command("/material select abc 2:4"),
            Some(Ok(MaterialCommand::Select {
                id: "abc".to_owned(),
                range: Some(MaterialRange::Lines(
                    InputAttachmentLineRange::new(2, 4).unwrap()
                )),
            }))
        );
        assert_eq!(
            material_command("/material select abc bytes:0:7"),
            Some(Ok(MaterialCommand::Select {
                id: "abc".to_owned(),
                range: Some(MaterialRange::Bytes { start: 0, end: 7 }),
            }))
        );
        assert_eq!(
            material_command("/material select abc none"),
            Some(Ok(MaterialCommand::Select {
                id: "abc".to_owned(),
                range: None
            }))
        );
        assert_eq!(
            material_command("/material replace abc 2 3:4"),
            Some(Ok(MaterialCommand::Replace {
                id: "abc".to_owned(),
                index: 2,
                range: MaterialRange::Lines(InputAttachmentLineRange::new(3, 4).unwrap()),
            }))
        );
        assert_eq!(
            material_command("/material replace abc 1 bytes:0:7"),
            Some(Ok(MaterialCommand::Replace {
                id: "abc".to_owned(),
                index: 1,
                range: MaterialRange::Bytes { start: 0, end: 7 },
            }))
        );
        assert_eq!(
            material_command("/material unselect abc 3"),
            Some(Ok(MaterialCommand::Unselect {
                id: "abc".to_owned(),
                index: 3,
            }))
        );
        for input in [
            "/material select a bytes:1:1",
            "/material select a bytes:3:2",
            "/material select a 0:1",
            "/material show a extra",
            "/material replace a 0 1:2",
            "/material replace a x 1:2",
            "/material replace a 1 none",
            "/material replace a 1 bytes:2:1",
            "/material replace a 1 1:2 extra",
            "/material unselect a 0",
            "/material unselect a -1",
            "/material unselect a 1 extra",
        ] {
            assert!(material_command(input).unwrap().is_err(), "{input}");
        }
        assert!(material_command("/materials").is_none());
    }

    #[test]
    fn skill_input_error_refers_to_session_available_skills() {
        let error = selected_skill("/skill shared").expect_err("a Skill command needs a task");
        let detail = error.to_string();
        assert!(detail.contains("/skills lists the Skills available in this Session"));
        assert!(!detail.contains("project skills"));
    }

    #[test]
    fn explicit_role_selection_is_distinct_from_skill_and_ordinary_input() {
        for input in [
            "ordinary task",
            "/skill reviewer inspect",
            "/coding-roles reviewer inspect",
        ] {
            assert_eq!(selected_coding_role(input).unwrap(), None, "{input}");
        }
        assert_eq!(
            selected_skill("/coding-role reviewer inspect").unwrap(),
            None
        );
        assert_eq!(
            selected_coding_role("  /coding-role\treviewer\ninspect this").unwrap(),
            Some("reviewer")
        );
        assert_eq!(
            selected_instruction_skill("/coding-role reviewer inspect").unwrap(),
            Some("reviewer")
        );
        assert_eq!(
            selected_instruction_skill("/skill reviewer inspect").unwrap(),
            Some("reviewer")
        );
        for input in [
            "/coding-role",
            "/coding-role reviewer",
            "/coding-role reviewer  ",
        ] {
            assert!(
                selected_instruction_skill(input)
                    .unwrap_err()
                    .to_string()
                    .contains("use /coding-role <name> <task>"),
                "{input}"
            );
        }
    }

    #[test]
    fn coding_role_capture_uses_original_skill_text_and_requires_coding() {
        const ROLE: &str = "---\nname: reviewer\ndescription: Review.\ncoding: {model: reviewer-v2, effort: null}\n---\nCaptured instructions.\n";
        let directory = tempfile::tempdir().unwrap();
        let role_path = directory.path().join(".agents/skills/reviewer/SKILL.md");
        let ordinary_path = directory.path().join(".agents/skills/ordinary/SKILL.md");
        let bad_path = directory.path().join(".agents/skills/broken/SKILL.md");
        for path in [&role_path, &ordinary_path, &bad_path] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        fs::write(&role_path, ROLE).unwrap();
        fs::write(
            &ordinary_path,
            "---\nname: ordinary\ndescription: Skill.\n---\nbody\n",
        )
        .unwrap();
        fs::write(
            &bad_path,
            "---\nname: broken\ndescription: Skill.\ncoding: {effort: 'bad token'}\n---\nbody\n",
        )
        .unwrap();
        let workspace = ManagedWorkspace::open(
            directory.path(),
            WorkspaceId::new("coding-role-capture").unwrap(),
        )
        .unwrap();
        let mut journal = SqliteRuntimeJournal::create(
            directory.path().join("runtime.db"),
            SessionId::new("coding-role-capture").unwrap(),
        )
        .unwrap();
        let cas = directory.path().join("runtime.cas");
        let capture = |journal: &mut SqliteRuntimeJournal, text: &str| {
            capture_input(
                &workspace,
                None,
                false,
                journal,
                &cas,
                text.to_owned(),
                Vec::new(),
            )
        };

        let ordinary = capture(&mut journal, "ordinary task").unwrap();
        assert!(ordinary.attachments.is_empty());
        let material = capture(&mut journal, "/skill reviewer inspect").unwrap();
        assert_eq!(material.attachments.len(), 1);
        assert_eq!(selected_coding_role(&material.text).unwrap(), None);
        let no_coding = capture(&mut journal, "/coding-role ordinary inspect").unwrap_err();
        assert!(
            no_coding
                .to_string()
                .contains("has no coding role definition")
        );
        assert!(capture(&mut journal, "/coding-role broken inspect").is_err());

        let selected = capture(&mut journal, "/coding-role reviewer inspect").unwrap();
        assert_eq!(selected.attachments.len(), 1);
        fs::write(&role_path, "replaced after capture").unwrap();
        fs::remove_file(&role_path).unwrap();
        let original = journal
            .read_cas_blob(&cas, selected.attachments[0].blob())
            .unwrap();
        assert_eq!(original, ROLE.as_bytes());
        assert_eq!(
            codepursuit_extensions::coding_role_preferences(
                std::str::from_utf8(&original).unwrap()
            )
            .unwrap(),
            Some(codepursuit_extensions::CodingRolePreferences {
                model: Some("reviewer-v2".to_owned()),
                effort: codepursuit_extensions::CodingRoleEffort::Default,
            })
        );
    }

    #[test]
    fn coding_role_capture_uses_existing_personal_skill_lookup() {
        let directory = tempfile::tempdir().unwrap();
        let workspace_root = directory.path().join("workspace");
        let personal_root = directory.path().join("personal");
        fs::create_dir_all(&workspace_root).unwrap();
        let skill = personal_root.join("skills/reviewer/SKILL.md");
        fs::create_dir_all(skill.parent().unwrap()).unwrap();
        let text = "---\nname: reviewer\ndescription: Personal role.\ncoding: {}\n---\nPersonal instructions.\n";
        fs::write(&skill, text).unwrap();
        let workspace =
            ManagedWorkspace::open(&workspace_root, WorkspaceId::new("role-workspace").unwrap())
                .unwrap();
        let personal =
            ManagedWorkspace::open(&personal_root, WorkspaceId::new("role-personal").unwrap())
                .unwrap();
        let mut journal = SqliteRuntimeJournal::create(
            directory.path().join("runtime.db"),
            SessionId::new("personal-coding-role").unwrap(),
        )
        .unwrap();
        let cas = directory.path().join("runtime.cas");
        let captured = capture_input(
            &workspace,
            Some(&personal),
            false,
            &mut journal,
            &cas,
            "/coding-role reviewer inspect".to_owned(),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            captured.attachments[0].path().as_str(),
            "personal:skills/reviewer/SKILL.md"
        );
        assert_eq!(
            journal
                .read_cas_blob(&cas, captured.attachments[0].blob())
                .unwrap(),
            text.as_bytes()
        );
    }

    #[test]
    fn command_paths_decode_quotes_and_escapes_without_shell_expansion() {
        for raw in [
            "/tmp/设计 note.txt",
            "'/tmp/设计 note.txt'",
            "\"/tmp/设计 note.txt\"",
            "/tmp/设计\\ note.txt",
        ] {
            assert_eq!(
                interactive_attachment_path(raw).unwrap().as_str(),
                "/tmp/设计 note.txt"
            );
        }
        assert_eq!(
            interactive_attachment_path("'/tmp/it'\\''s a note.txt'")
                .unwrap()
                .as_str(),
            "/tmp/it's a note.txt"
        );
        assert_eq!(
            interactive_attachment_path("/tmp/$(echo not-a-command).txt")
                .unwrap()
                .as_str(),
            "/tmp/$(echo not-a-command).txt"
        );
        for raw in ["'/tmp/unclosed", "/tmp/trailing\\", "'/tmp/one' '/tmp/two'"] {
            assert!(interactive_attachment_path(raw).is_err(), "{raw:?}");
        }
    }

    #[test]
    fn personal_skill_labels_cannot_fall_through_to_local_attachment_reads() {
        let root = std::env::temp_dir().join(format!(
            "codepursuit-personal-attachment-test-{}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let workspace = ManagedWorkspace::open(
            &root,
            WorkspaceId::new("personal-attachment-test".to_owned()).unwrap(),
        )
        .unwrap();
        let path = InputAttachmentPath::new("personal:skills/demo/SKILL.md").unwrap();

        let error = read_attachment_source(&workspace, &path).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("can only be attached through /skill")
        );

        drop(workspace);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn material_labels_are_not_attachment_file_paths() {
        for raw in ["material:abc#1", "'material:abc#1'", "\"material:abc#1\""] {
            assert!(
                interactive_attachment_path(raw)
                    .unwrap_err()
                    .contains("not file paths")
            );
        }
        assert!(parse_attachment_path("material:abc#1").is_err());
    }

    #[test]
    fn argv_paths_remain_literal_and_home_shorthand_is_explicit() {
        for path in ["/tmp/'quoted'.txt", "/tmp/literal\\backslash.txt"] {
            assert_eq!(parse_attachment_path(path).unwrap().as_str(), path);
        }
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            parse_attachment_path("~/Desktop/design.png")
                .unwrap()
                .as_str(),
            Path::new(&home)
                .join("Desktop/design.png")
                .to_str()
                .unwrap()
        );
        assert_eq!(
            parse_attachment_path("~//Desktop/design.png")
                .unwrap()
                .as_str(),
            format!("{home}//Desktop/design.png")
        );
        assert_eq!(
            parse_attachment_path("~other/note.txt").unwrap().as_str(),
            "~other/note.txt"
        );
    }

    #[test]
    fn windows_translation_only_applies_to_absolute_windows_syntax() {
        for path in [
            r"C:\Users\me\design.png",
            "D:/Design/note.txt",
            r"\\wsl.localhost\Ubuntu\tmp\file",
        ] {
            assert!(is_windows_path(path), "{path:?}");
        }
        for path in [
            "design.txt",
            "/tmp/design.txt",
            "C:relative.txt",
            "https://example.com/file",
        ] {
            assert!(!is_windows_path(path), "{path:?}");
        }
    }

    #[test]
    fn pasted_image_paths_require_one_explicit_local_image_source() {
        for (raw, expected) in [
            ("/tmp/not-read.PNG", "/tmp/not-read.PNG"),
            ("'/tmp/design note.webp'", "/tmp/design note.webp"),
            (r"/tmp/design\ note.jpg", "/tmp/design note.jpg"),
        ] {
            assert_eq!(
                pasted_image_attachment_path(raw).expect(raw).as_str(),
                expected
            );
        }
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            pasted_image_attachment_path("~/Desktop/design.png")
                .unwrap()
                .as_str(),
            Path::new(&home)
                .join("Desktop/design.png")
                .to_str()
                .unwrap()
        );
        if let Ok(output) = Command::new("wslpath")
            .args(["-u", "--", r"C:\Users\me\Desktop\design.PNG"])
            .output()
            && output.status.success()
        {
            let expected = String::from_utf8(output.stdout)
                .unwrap()
                .trim_end_matches('\n')
                .to_owned();
            for raw in [
                r"C:\Users\me\Desktop\design.PNG",
                r#""C:\Users\me\Desktop\design.PNG""#,
            ] {
                assert_eq!(
                    pasted_image_attachment_path(raw).unwrap().as_str(),
                    expected
                );
            }
        }

        for raw in [
            "design.png",
            "/tmp/notes.txt",
            "https://example.test/image.png",
            "file:///tmp/image.png",
            "Please inspect /tmp/image.png",
            "/tmp/one.png /tmp/two.png",
            "\"/tmp/one.png /tmp/two.png\"",
            "/tmp/one.png\n/tmp/two.png",
            "\n/tmp/one.png",
            "'/tmp/unclosed.png",
        ] {
            assert!(pasted_image_attachment_path(raw).is_none(), "{raw:?}");
        }
    }

    #[test]
    fn ascii_pdf_is_not_a_text_attachment_or_line_source_without_an_extension() {
        let path = InputAttachmentPath::new("report").unwrap();
        let source = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";
        let range = InputAttachmentLineRange::new(2, 3).unwrap();
        assert!(
            media_type(&path, source)
                .unwrap_err()
                .to_string()
                .contains("Extract the required pages")
        );
        assert!(select_complete_lines(&path, source, range).is_err());
        assert_eq!(
            media_type(&path, b"%PDF- is a file signature.").unwrap(),
            "text/plain"
        );
    }

    #[test]
    fn line_range_capture_preserves_original_lf_crlf_and_unterminated_bytes() {
        let path = InputAttachmentPath::new("notes #1:2.txt").unwrap();
        let source = b"first\r\nsecond\nlast";
        let selected =
            select_complete_lines(&path, source, InputAttachmentLineRange::new(1, 2).unwrap())
                .unwrap();
        assert_eq!(selected, b"first\r\nsecond\n");
        let final_line =
            select_complete_lines(&path, source, InputAttachmentLineRange::new(3, 3).unwrap())
                .unwrap();
        assert_eq!(final_line, b"last");
    }

    #[test]
    fn material_line_ranges_preserve_original_bytes_and_support_large_lines() {
        let long_line = "中".repeat(MAX_CONTEXT_FRAGMENT_BYTES / 3 + 1);
        let source = format!("first\r\n\t{long_line}\r\n尾");
        let selected =
            line_byte_range(&source, InputAttachmentLineRange::new(2, 3).unwrap()).unwrap();
        assert_eq!(&source[selected], format!("\t{long_line}\r\n尾"));
        let final_line =
            line_byte_range(&source, InputAttachmentLineRange::new(3, 3).unwrap()).unwrap();
        assert_eq!(&source[final_line], "尾");
        assert!(line_byte_range(&source, InputAttachmentLineRange::new(4, 4).unwrap()).is_err());
        assert!(line_byte_range("one\n", InputAttachmentLineRange::new(2, 2).unwrap()).is_err());
        assert!(line_byte_range("", InputAttachmentLineRange::new(1, 1).unwrap()).is_err());
    }

    #[test]
    fn material_chunks_concatenate_exact_utf8_bytes_across_the_limit() {
        let source = format!(
            "{}🙂\r\n\t{}尾",
            "x".repeat(MAX_CONTEXT_FRAGMENT_BYTES - 1),
            "中".repeat(MAX_CONTEXT_FRAGMENT_BYTES / 3 + 1)
        );
        let chunks: Vec<&str> = material_text_chunks(&source).collect();
        assert!(chunks.len() > 2);
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.len() <= MAX_CONTEXT_FRAGMENT_BYTES)
        );
        assert_eq!(chunks[0].len(), MAX_CONTEXT_FRAGMENT_BYTES - 1);
        assert_eq!(chunks.concat().as_bytes(), source.as_bytes());
        assert_eq!(material_text_chunks("").count(), 0);
    }

    #[test]
    fn line_range_rejects_invalid_bounds_binary_and_oversize_excerpt() {
        let path = InputAttachmentPath::new("notes.txt").unwrap();
        let source = b"first\nsecond";
        for (start, end) in [(0, 1), (2, 1), (1, 3)] {
            let range = InputAttachmentLineRange::new(start, end);
            if start == 0 || end < start {
                assert!(range.is_none());
            } else {
                assert!(select_complete_lines(&path, source, range.unwrap()).is_err());
            }
        }
        assert!(
            select_complete_lines(
                &path,
                b"text\0binary",
                InputAttachmentLineRange::new(1, 1).unwrap(),
            )
            .is_err()
        );
        let oversized = vec![b'x'; MAX_CONTEXT_FRAGMENT_BYTES + 1];
        assert!(
            select_complete_lines(
                &path,
                &oversized,
                InputAttachmentLineRange::new(1, 1).unwrap(),
            )
            .is_err()
        );
    }

    #[test]
    fn attach_lines_command_keeps_hash_colon_and_space_path_characters_literal() {
        let AttachmentCommand::AttachLines { range, path } =
            attachment_command("/attach-lines 12:18 '/tmp/a # b:c.txt'").unwrap()
        else {
            panic!("expected line attachment command");
        };
        let range = parse_attachment_line_range(&range).unwrap();
        assert_eq!((range.start(), range.end()), (12, 18));
        assert_eq!(
            interactive_attachment_path(&path).unwrap().as_str(),
            "/tmp/a # b:c.txt"
        );
        assert!(parse_attachment_line_range("0:3").is_err());
        assert!(parse_attachment_line_range("4:3").is_err());
        assert!(parse_attachment_line_range("3:4:5").is_err());
    }
}
