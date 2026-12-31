use super::super::changes::ChangesSnapshot;
use super::super::{style, ui_text};
use crate::terminal_text::{single_line_terminal_text, terminal_text};
use crate::{ChangeFile, ChangePatch, ChangeScope};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) fn render_changes(frame: &mut Frame<'_>, area: Rect, snapshot: &ChangesSnapshot) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (list, patch) = changes_panes(area, snapshot.filter_editing);
    render_file_list(frame, list, snapshot);
    render_patch(frame, patch, snapshot);
}

pub(in crate::tui) fn patch_page_step(area: Rect) -> usize {
    patch_inner(area).height.max(1) as usize
}

pub(in crate::tui) fn initial_patch_scroll(snapshot: &ChangesSnapshot, body: Rect) -> usize {
    let Some(patch) = &snapshot.patch else {
        return 0;
    };
    let inner = patch_inner(changes_patch_area(body, snapshot.filter_editing));
    patch_layout(patch, inner.width).initial_scroll(inner.height as usize)
}

pub(in crate::tui) fn patch_scroll_limit(patch: &ChangePatch, area: Rect) -> usize {
    let inner = patch_inner(area);
    patch_layout(patch, inner.width).scroll_limit(inner.height as usize)
}

pub(in crate::tui) fn reflow_patch_scroll(
    patch: &ChangePatch,
    scroll: usize,
    old_area: Rect,
    new_area: Rect,
) -> usize {
    let old_inner = patch_inner(old_area);
    let new_inner = patch_inner(new_area);
    let old_layout = patch_layout(patch, old_inner.width);
    let new_layout = patch_layout(patch, new_inner.width);
    // Match the line actually visible at the top, even if the previous scroll
    // had already been clamped by rendering after a height-only change.
    let old_scroll = scroll
        .min(old_layout.scroll_limit(old_inner.height as usize))
        .min(old_layout.lines.len() - 1);
    let line = old_layout.logical_line(old_scroll);
    let wrapped_offset = old_scroll - old_layout.line_offsets[line];
    let new_line_height = new_layout.line_offsets[line + 1] - new_layout.line_offsets[line];
    let new_scroll =
        new_layout.line_offsets[line] + wrapped_offset.min(new_line_height.saturating_sub(1));
    new_scroll.min(new_layout.scroll_limit(new_inner.height as usize))
}

pub(in crate::tui) fn changes_patch_area(area: Rect, filter_editing: bool) -> Rect {
    changes_panes(area, filter_editing).1
}

fn changes_panes(area: Rect, filter_editing: bool) -> (Rect, Rect) {
    const LIST_WIDTH: u16 = 32;
    const MIN_PATCH_WIDTH: u16 = 80 + 2;
    if area.width >= LIST_WIDTH + MIN_PATCH_WIDTH {
        let [list, patch] =
            Layout::horizontal([Constraint::Length(LIST_WIDTH), Constraint::Min(1)]).areas(area);
        (list, patch)
    } else {
        // Two borders, the filter, and the selected file; editing adds help.
        let list_height = (4 + u16::from(filter_editing)).min(area.height.saturating_sub(1));
        let [list, patch] =
            Layout::vertical([Constraint::Length(list_height), Constraint::Min(1)]).areas(area);
        (list, patch)
    }
}

fn patch_inner(area: Rect) -> Rect {
    Block::default().borders(Borders::ALL).inner(area)
}

fn render_file_list(frame: &mut Frame<'_>, area: Rect, snapshot: &ChangesSnapshot) {
    let matching = snapshot.matching_files.len();
    let suffix = if matching > 0 && area.width >= 55 {
        let source = if snapshot.managed_mode {
            ui_text("Session records", "会话记录")
        } else {
            ui_text("Author unknown", "作者未知")
        };
        format!(
            " · {} {}/{matching} · {source}",
            ui_text("File", "文件"),
            snapshot.selected + 1
        )
    } else {
        String::new()
    };
    let label = ui_text(" Changes · ", " 变更 · ");
    let available = usize::from(area.width).saturating_sub(label.width() + suffix.width() + 3);
    let workspace = shorten(
        &single_line_terminal_text(snapshot.workspace_id.as_str()),
        available,
    );
    let title = format!("{label}{workspace}{suffix} ");
    let block = Block::default()
        .title(title)
        .title_style(style::body())
        .borders(Borders::ALL)
        .border_style(style::muted());
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let filter_height = u16::from(snapshot.filter_editing).saturating_add(1);
    let [filter_area, files_area] =
        Layout::vertical([Constraint::Length(filter_height), Constraint::Min(1)]).areas(inner);
    render_filter(frame, filter_area, snapshot);

    let Some(listing) = &snapshot.listing else {
        let message = if snapshot.loading {
            ui_text("Reading workspace changes…", "正在读取工作区变更…")
        } else {
            ui_text("No change listing", "没有变更列表")
        };
        frame.render_widget(Paragraph::new(message).style(style::muted()), files_area);
        return;
    };
    if listing.files.is_empty() {
        frame.render_widget(
            Paragraph::new(ui_text("No changed files", "没有变更的文件")).style(style::muted()),
            files_area,
        );
        return;
    }
    if snapshot.matching_files.is_empty() {
        frame.render_widget(
            Paragraph::new(ui_text("No matching files", "没有匹配的文件")).style(style::muted()),
            files_area,
        );
        return;
    }
    let capacity = files_area.height.max(1) as usize;
    let max_start = snapshot.matching_files.len().saturating_sub(capacity);
    let start = snapshot
        .list_scroll
        .min(max_start)
        .max(snapshot.selected.saturating_sub(capacity.saturating_sub(1)));
    let lines = snapshot
        .matching_files
        .iter()
        .enumerate()
        .skip(start)
        .take(capacity)
        .map(|(position, file_index)| {
            file_line(
                position,
                &listing.files[*file_index],
                snapshot.selected,
                files_area.width,
                snapshot.matching_files.len(),
            )
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), files_area);
}

fn render_filter(frame: &mut Frame<'_>, area: Rect, snapshot: &ChangesSnapshot) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let total = snapshot
        .listing
        .as_ref()
        .map_or(0, |listing| listing.files.len());
    let matching = snapshot.matching_files.len();
    let query = terminal_text(&snapshot.query).into_owned();
    let label_style = if snapshot.filter_editing {
        style::warning()
    } else {
        style::body()
    };
    let label = ui_text(" / filter: ", " / 筛选 ");
    let count = format!(" · {matching}/{total} {}", ui_text("files", "个文件"));
    let label_width = Line::from(label).width();
    let count_width = Line::from(count.as_str()).width();
    let query_limit = usize::from(area.width).saturating_sub(label_width + count_width);
    let displayed_query = if snapshot.query.is_empty() {
        shorten(ui_text("type to filter", "输入关键词筛选"), query_limit)
    } else if snapshot.filter_editing {
        shorten_from_end(&query, query_limit)
    } else {
        shorten(&query, query_limit)
    };
    let query_width = if snapshot.query.is_empty() {
        0
    } else {
        Line::from(displayed_query.as_str()).width()
    };
    let filter_line = Line::from(vec![
        Span::styled(label, label_style),
        Span::raw(displayed_query),
        Span::raw(count),
    ]);
    let mut lines = vec![filter_line];
    if snapshot.filter_editing && area.height > 1 {
        lines.push(Line::from(Span::styled(
            ui_text(" Enter keep · Esc clear", " Enter 保留 · Esc 清空"),
            style::warning(),
        )));
    }
    frame.render_widget(Paragraph::new(lines), area);
    if snapshot.filter_editing {
        let cursor_x = area.x.saturating_add(
            (label_width + query_width).min(area.width.saturating_sub(1) as usize) as u16,
        );
        frame.set_cursor_position((cursor_x, area.y));
    }
}

fn file_line(
    index: usize,
    file: &ChangeFile,
    selected: usize,
    width: u16,
    matching: usize,
) -> Line<'static> {
    let style = if index == selected {
        style::selected()
    } else {
        style::body()
    };
    let marker = if index == selected { ">" } else { " " };
    let number = if width < 53 && index == selected {
        format!("{}/{} ", index + 1, matching)
    } else {
        String::new()
    };
    let label = format!(
        "{marker} {number}{} ",
        single_line_terminal_text(&file.status)
    );
    let path = single_line_terminal_text(&file.path);
    let path = shorten_from_end(&path, usize::from(width).saturating_sub(label.width()));
    Line::from(vec![Span::styled(label, style), Span::styled(path, style)]).style(style)
}

fn selected_file(snapshot: &ChangesSnapshot) -> Option<&ChangeFile> {
    let index = *snapshot.matching_files.get(snapshot.selected)?;
    snapshot.listing.as_ref()?.files.get(index)
}

fn render_patch(frame: &mut Frame<'_>, area: Rect, snapshot: &ChangesSnapshot) {
    let (view_label, toggle_label) = if snapshot.managed_mode {
        (ui_text("History", "历史"), "m: Git")
    } else {
        ("Git", ui_text("m: History", "m 切换历史"))
    };
    let scope = scope_label(&snapshot.scope, area.width);
    let title = selected_file(snapshot).map_or_else(
        || format!(" {view_label} · {scope} · {toggle_label} "),
        |file| {
            let fixed = format!(" {view_label} · {scope} ·  · {toggle_label} ");
            let path_width =
                usize::from(area.width.saturating_sub(2)).saturating_sub(fixed.width());
            let path = single_line_terminal_text(&file.path);
            let path = shorten_from_end(&path, path_width);
            format!(" {view_label} · {scope} · {path} · {toggle_label} ")
        },
    );
    let block = Block::default()
        .title(title)
        .title_style(style::body())
        .borders(Borders::ALL)
        .border_style(style::muted());
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if snapshot
        .listing
        .as_ref()
        .is_some_and(|listing| !listing.files.is_empty() && snapshot.matching_files.is_empty())
    {
        frame.render_widget(
            Paragraph::new(ui_text("No matching files", "没有匹配的文件")).style(style::muted()),
            inner,
        );
        return;
    }

    if let Some(error) = &snapshot.error {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(
                    ui_text("Could not read changes", "无法读取变更"),
                    style::warning(),
                )),
                Line::from(terminal_text(error).into_owned()),
            ])
            .wrap(Wrap { trim: false }),
            inner,
        );
        return;
    }
    if snapshot.loading && snapshot.patch.is_none() {
        frame.render_widget(
            Paragraph::new(ui_text("Reading diff…", "正在读取差异…")).style(style::muted()),
            inner,
        );
        return;
    }
    let Some(patch) = &snapshot.patch else {
        frame.render_widget(
            Paragraph::new(ui_text(
                "Select a changed file to view its unified diff",
                "选择变更的文件，查看差异",
            ))
            .style(style::muted())
            .wrap(Wrap { trim: false }),
            inner,
        );
        return;
    };
    let layout = patch_layout(patch, inner.width);
    let scroll = snapshot
        .patch_scroll
        .min(layout.scroll_limit(inner.height as usize));
    let rows = layout
        .lines
        .into_iter()
        .skip(scroll)
        .take(inner.height as usize);
    frame.render_widget(Paragraph::new(rows.collect::<Vec<_>>()), inner);
}

struct PatchLayout {
    lines: Vec<Line<'static>>,
    line_offsets: Vec<usize>,
    first_edit: Option<(usize, usize)>,
}

impl PatchLayout {
    fn logical_line(&self, row: usize) -> usize {
        self.line_offsets.partition_point(|offset| *offset <= row) - 1
    }

    fn initial_scroll(&self, height: usize) -> usize {
        // Keep the adjacent context, even with long Git paths or wrapped context lines.
        self.first_edit.map_or(0, |(context, edit)| {
            context.max(edit.saturating_sub(3.min(height / 3)))
        })
    }

    fn scroll_limit(&self, height: usize) -> usize {
        // Even a short patch can start at the hunk. PageUp reveals all Git metadata.
        self.lines
            .len()
            .saturating_sub(height)
            .max(self.initial_scroll(height))
    }
}

struct Hunk {
    old: std::ops::Range<usize>,
    new: std::ops::Range<usize>,
    digits: usize,
}

impl Hunk {
    fn parse(header: &str) -> Option<Self> {
        fn range(value: &str) -> Option<std::ops::Range<usize>> {
            let (start, count) = value.split_once(',').unwrap_or((value, "1"));
            let start = start.parse::<usize>().ok()?;
            Some(start..start.checked_add(count.parse().ok()?)?)
        }
        let (ranges, _) = header.strip_prefix("@@ -")?.split_once(" @@")?;
        let (old, new) = ranges.split_once(" +")?;
        let old = range(old)?;
        let new = range(new)?;
        let last = old.end.max(new.end).saturating_sub(1);
        let digits = last.max(10).ilog10() as usize + 1;
        Some(Self { old, new, digits })
    }

    fn number(&mut self, sign: u8) -> Option<usize> {
        match sign {
            b'-' => self.old.next(),
            b'+' => self.new.next(),
            b' ' => {
                self.old.next()?;
                self.new.next()
            }
            _ => None,
        }
    }
}

fn patch_layout(patch: &ChangePatch, width: u16) -> PatchLayout {
    let mut lines = Vec::new();
    let mut line_offsets = Vec::new();
    // Keep capture warnings visible instead of scrolling past them on open.
    let can_focus = patch.omitted_bytes == 0 && !patch.text.starts_with("Git ");
    let mut first_edit = None;
    let mut context_start = 0;
    let mut hunk = None::<Hunk>;
    if patch.omitted_bytes > 0 {
        line_offsets.push(0);
        lines.push(Line::styled(
            format!("… {} diff bytes omitted …", patch.omitted_bytes),
            style::warning(),
        ));
    }
    for raw in patch.text.split_terminator('\n') {
        line_offsets.push(lines.len());
        let mut prefix = Line::default();
        // With diff.suppressBlankEmpty, empty context lines have no leading space.
        let raw = if raw.is_empty()
            && hunk
                .as_ref()
                .is_some_and(|h| !h.old.is_empty() && !h.new.is_empty())
        {
            " "
        } else {
            raw
        };
        let (text, style) = if raw.starts_with("@@") {
            hunk = Hunk::parse(raw);
            (raw, style::warning())
        } else if let Some(hunk) = &mut hunk
            && let Some(&sign) = raw.as_bytes().first()
            && let Some(number) = hunk.number(sign)
        {
            let code = &raw[1..];
            let sign = char::from(sign);
            if sign != ' ' && can_focus {
                first_edit.get_or_insert((context_start, lines.len()));
            }
            // A faint ANSI red or green must not hide the sign, location or code.
            let (accent, marker) = match sign {
                '+' => (style::added(), Span::styled(" +", style::warning())),
                '-' => (style::removed(), Span::styled(" -", style::warning())),
                _ => (style::body(), Span::raw("  ")),
            };
            prefix = Line::from(vec![
                Span::raw(format!("{number:>digits$} ", digits = hunk.digits)),
                Span::styled("│", accent),
                marker,
            ]);
            (code, style::body())
        } else if raw.starts_with("+++ ") || raw.starts_with("--- ") {
            (raw, style::warning())
        } else {
            (raw, style::body())
        };
        let text = terminal_text(text).replace('\t', "    ");
        let numbered = !prefix.spans.is_empty();
        let available = width.saturating_sub(prefix.width() as u16 + u16::from(numbered));
        let row = |mut line: Line<'static>, part: String, continued: bool| {
            if numbered {
                if continued {
                    line.push_span("↳");
                } else if part.starts_with(['+', '-']) {
                    // Separate the diff sign from leading operators such as ++i and --i.
                    line.push_span(" ");
                }
            }
            line.push_span(part);
            line.style(style)
        };
        if text.width() <= usize::from(available) {
            lines.push(row(prefix, text, false));
        } else {
            let wrapped = super::InputRows::new(&text, available);
            for (i, part) in wrapped.lines().filter(|part| !part.is_empty()).enumerate() {
                lines.push(row(prefix.clone(), part.to_owned(), i != 0));
            }
        }
        if raw.starts_with("@@") {
            context_start = lines.len();
        }
    }
    if lines.is_empty() {
        line_offsets.push(0);
        lines.push(Line::styled("No diff", style::muted()));
    }
    line_offsets.push(lines.len());
    PatchLayout {
        lines,
        line_offsets,
        first_edit,
    }
}

struct VerificationEntry {
    summary: Vec<Line<'static>>,
    task_detail: Option<Line<'static>>,
    roots_detail: Option<Line<'static>>,
    location: Line<'static>,
    edit: Vec<Line<'static>>,
}

impl VerificationEntry {
    fn required_height(&self) -> usize {
        self.summary.len() + self.edit.len()
    }

    fn full_height(&self) -> usize {
        self.required_height()
            + usize::from(self.task_detail.is_some())
            + usize::from(self.roots_detail.is_some())
            + 1
    }
}

fn shorten_workspace_path(root: &str, path: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if width == 1 {
        return "…".to_owned();
    }
    if root.width() + path.width() < width {
        return format!("{root}:{path}");
    }
    let available = width - 1;
    let path_reserve = path.width().min(available / 2);
    let root_width = root.width().min(available - path_reserve);
    let path_width = available - root_width;
    format!(
        "{}:{}",
        shorten(root, root_width),
        shorten_from_end(path, path_width)
    )
}

fn verification_edit_lines(
    edit: &crate::changes::RecordedVerificationEdit,
    label: &str,
    compact_label: &str,
    width: usize,
    single_line: bool,
) -> Vec<Line<'static>> {
    let root = single_line_terminal_text(edit.workspace_id.as_str());
    let path = single_line_terminal_text(&edit.path);
    let compact = format!("{compact_label}{root}:{path}");
    let lines = if label.width() <= width {
        vec![label.to_owned()]
    } else if compact.width() <= width {
        vec![compact]
    } else if width > 32 || single_line {
        vec![format!(
            "{compact_label}{}",
            shorten_workspace_path(&root, &path, width.saturating_sub(compact_label.width()))
        )]
    } else {
        vec![
            shorten(&format!("{compact_label}{root}"), width),
            format!("  {}", shorten_from_end(&path, width.saturating_sub(2))),
        ]
    };
    lines
        .into_iter()
        .map(|line| Line::from(Span::styled(line, style::warning())))
        .collect()
}

fn verification_entry(
    verification: &crate::RecordedVerification,
    width: u16,
    compact: bool,
) -> VerificationEntry {
    let width = usize::from(width);
    let (visible_roots, _) = crate::changes::verification_location_labels(verification);
    let visible_roots = single_line_terminal_text(&visible_roots);
    let compact_roots = verification.workspace_ids.as_ref().map_or_else(
        || "roots=unknown".to_owned(),
        |roots| {
            format!(
                "roots={}",
                roots
                    .iter()
                    .map(|id| single_line_terminal_text(id.as_str()))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        },
    );
    let separator = " · ";
    let cwd_workspace_id = verification.cwd_workspace_id.as_ref().map_or_else(
        || "unknown".to_owned(),
        |id| single_line_terminal_text(id.as_str()),
    );
    let cwd_path = verification
        .cwd
        .as_deref()
        .map_or_else(|| "unknown".to_owned(), single_line_terminal_text);
    let cwd_length = cwd_workspace_id.width() + 1 + cwd_path.width();
    let command = single_line_terminal_text(&verification.command);
    let mut task_line = None;
    let mut task_detail = None;
    let outcome = if let Some(background) = &verification.background {
        let status = match verification.conclusion.as_str() {
            "passed" => "passed",
            "failed" => "failed",
            _ => match background.state.as_str() {
                "starting" => "starting",
                "running" => "running",
                "stop_requested" => "stopping",
                "cancelled" => "cancelled",
                "timed_out" => "timed out",
                "launch_failed" | "failed" => "launch failed",
                _ => "unknown",
            },
        };
        let task = background
            .task_id
            .as_deref()
            .map_or_else(|| "task not created".to_owned(), single_line_terminal_text);
        let mut outcome = format!("{status} · {task}");
        if outcome.width() > width {
            outcome = format!("{status} {task}");
        }
        let available =
            width.saturating_sub(outcome.width() + 2 * separator.width() + "cwd=".width());
        let cwd_reserve = cwd_length.min(available / 2);
        let command_would_be_shortened = command.width() > available - cwd_reserve;
        if compact {
            outcome = status.to_owned();
        } else if (outcome.width() > width || command_would_be_shortened) && task.width() <= width {
            outcome = status.to_owned();
            task_line = Some(Line::from(task));
        }
        if let Some(code) = verification.exit_code {
            let exit = format!(" · exit {code}");
            if let Some(line) = task_line.as_mut() {
                if line.width() + exit.width() <= width {
                    line.spans.push(Span::raw(exit));
                } else {
                    task_detail = Some(Line::from(format!("exit {code}")));
                }
            } else if outcome.width() + exit.width() <= width {
                outcome.push_str(&exit);
            } else {
                task_detail = Some(Line::from(format!("exit {code}")));
            }
        }
        if background.state == "exited"
            && !matches!(verification.conclusion.as_str(), "passed" | "failed")
        {
            task_detail = Some(Line::from(shorten(
                &format!(
                    "task state=exited · {}",
                    single_line_terminal_text(&verification.conclusion)
                ),
                width,
            )));
        } else if verification.conclusion == "no conclusion (launch outcome unknown)" {
            task_detail = Some(Line::from(shorten("launch outcome unknown", width)));
        }
        shorten(&outcome, width)
    } else {
        let exit = verification
            .exit_code
            .map_or_else(|| "exit ?".to_owned(), |code| format!("exit {code}"));
        shorten(
            &format!(
                "{} · {}",
                single_line_terminal_text(&verification.conclusion),
                exit
            ),
            width,
        )
    };
    let (command_width, cwd_width) = if task_line.is_some() {
        let available = width.saturating_sub(outcome.width() + separator.width());
        let command_width = command.width().min(available);
        let cwd_width =
            available.saturating_sub(command_width + separator.width() + "cwd=".width());
        (command_width, cwd_width)
    } else {
        let available =
            width.saturating_sub(outcome.width() + 2 * separator.width() + "cwd=".width());
        let cwd_reserve = cwd_length.min(available / 2);
        let command_width = command.width().min(available - cwd_reserve);
        (command_width, available - command_width)
    };
    let command = shorten(&command, command_width);
    let cwd_summary = shorten_workspace_path(&cwd_workspace_id, &cwd_path, cwd_width);
    let mut summary = outcome;
    if !command.is_empty() {
        summary.push_str(separator);
        summary.push_str(&command);
    }
    if !cwd_summary.is_empty() {
        summary.push_str(separator);
        summary.push_str("cwd=");
        summary.push_str(&cwd_summary);
    }
    let roots_width = width.saturating_sub(summary.width() + separator.width());
    let roots_detail = if visible_roots.width() <= roots_width {
        summary.push_str(separator);
        summary.push_str(&visible_roots);
        None
    } else {
        let roots = if visible_roots.width() <= width {
            &visible_roots
        } else {
            &compact_roots
        };
        Some(Line::from(shorten(roots, width)))
    };
    let cwd_prefix = format!("cwd_workspace_id={cwd_workspace_id} cwd=");
    let cwd = shorten_from_end(&cwd_path, width.saturating_sub(cwd_prefix.width()));
    let location = shorten(&format!("{cwd_prefix}{cwd}"), width);

    let mut summary = vec![Line::from(summary)];
    summary.extend(task_line);
    let both_edits =
        verification.subsequent_edit.is_some() && verification.uncertain_edit.is_some();
    let mut edit = Vec::new();
    if let Some(known) = &verification.subsequent_edit {
        edit.extend(verification_edit_lines(
            known,
            &known.label(),
            "Edit: ",
            width,
            both_edits,
        ));
    }
    if let Some(uncertain) = &verification.uncertain_edit {
        edit.extend(verification_edit_lines(
            uncertain,
            &uncertain.uncertain_label(),
            "Order unknown: ",
            width,
            both_edits,
        ));
    }
    VerificationEntry {
        summary,
        task_detail,
        roots_detail,
        location: Line::from(location),
        edit,
    }
}

fn latest_file_baseline(
    snapshot: &ChangesSnapshot,
) -> Option<(
    usize,
    &crate::RecordedVerification,
    &crate::RecordedVerificationFile,
)> {
    let selected = selected_file(snapshot)?;
    // A command can see several roots. Each baseline path belongs to its own root.
    snapshot
        .verifications
        .iter()
        .rev()
        .enumerate()
        .find_map(|(index, check)| {
            let file = check.file_baseline.as_ref()?.files.iter().find(|file| {
                file.workspace_id == snapshot.workspace_id && file.path == selected.path
            })?;
            Some((index, check, file))
        })
}

fn session_check_scope(
    check: &crate::RecordedVerification,
    root: &codepursuit_protocol::WorkspaceId,
) -> &'static str {
    if check.cwd_workspace_id.as_ref().is_some_and(|id| id != root)
        || check
            .file_baseline
            .as_ref()
            .is_some_and(|baseline| baseline.files.iter().all(|file| &file.workspace_id != root))
    {
        "other root"
    } else if check.file_baseline.is_some() {
        "other files"
    } else {
        "no file baseline"
    }
}

fn check_summary(check: &crate::RecordedVerification, prefix: &str, width: u16) -> Line<'static> {
    let width = width.saturating_sub(prefix.width() as u16);
    let mut line = verification_entry(check, width, true).summary.remove(0);
    if !prefix.is_empty() {
        line.spans
            .insert(0, Span::styled(prefix.to_owned(), style::warning()));
    }
    line.style(if check.conclusion == "failed" {
        style::warning()
    } else {
        style::body()
    })
}

pub(super) fn render_latest_check(frame: &mut Frame<'_>, area: Rect, snapshot: &ChangesSnapshot) {
    let Some(latest) = snapshot.verifications.last() else {
        return;
    };
    let tracked = latest_file_baseline(snapshot);
    let (newer, check) = tracked.map_or((0, latest), |(index, check, _)| (index, check));
    let scope = session_check_scope(latest, &snapshot.workspace_id);
    let width = usize::from(area.width);
    const UNCHECKED: &str = "Current version unchecked";
    let status = if let Some((_, _, file)) = tracked
        && file.before_vs_after() == crate::VerificationFileVersionRelation::Different
    {
        "Changed during check".into()
    } else if let Some(edit) = &check.subsequent_edit {
        edit.label()
    } else if check.uncertain_edit.is_some() {
        "Managed edit order unknown".into()
    } else {
        UNCHECKED.into()
    };

    // --list and v start at the newest session check. Only that check
    // can be compared without selecting its attempt and effect.
    let hint = match tracked {
        Some((0, _, _)) => " · Esc → /changes --check-files",
        Some(_) => " · Esc → /changes --check-files --list",
        None => "",
    };
    let details = if newer > 0 { " · v details" } else { "" };
    let room = width.saturating_sub(details.width());
    let hint = if room >= hint.width() + UNCHECKED.width() {
        hint
    } else {
        ""
    };
    let status = shorten(&status, room.saturating_sub(hint.width()));
    let status = Line::styled(format!("{status}{details}{hint}"), style::warning());
    let lines = if newer > 0 {
        let (file_label, latest_label) = if width >= 60 {
            (
                format!("File baseline (#{} in list) · ", newer + 1),
                format!("Latest session ({scope}) · "),
            )
        } else {
            ("Baseline · ".into(), "Latest · ".into())
        };
        vec![
            check_summary(check, &file_label, area.width),
            status,
            check_summary(latest, &latest_label, area.width),
        ]
    } else {
        let heading = if tracked.is_some() {
            "Latest file baseline".into()
        } else if width >= 60 {
            format!("Latest session check · {scope}")
        } else {
            "Latest session check".into()
        };
        let count = snapshot.verifications.len();
        vec![
            Line::styled(format!("{heading} · v details ({count})"), style::warning()),
            check_summary(latest, "", area.width),
            status,
        ]
    };
    frame.render_widget(Paragraph::new(lines), area);
}

pub(super) fn verification_panel_height(
    verifications: &[crate::RecordedVerification],
    width: u16,
) -> u16 {
    let width = width.saturating_sub(2);
    if width == 0 {
        return 6;
    }
    let rows = verifications
        .iter()
        .rev()
        .take(2)
        .map(|verification| verification_entry(verification, width, false).full_height())
        .sum::<usize>();
    // Two borders and the reminder, while leaving room for the diff.
    (rows + 3).clamp(6, 12) as u16
}

pub(super) fn render_verifications(frame: &mut Frame<'_>, area: Rect, snapshot: &ChangesSnapshot) {
    if area.width == 0 || area.height == 0 || snapshot.verifications.is_empty() {
        return;
    }
    let capacity = area.height.saturating_sub(2) as usize;
    let total = snapshot.verifications.len();
    let width = area.width.saturating_sub(2);
    let mut remaining = capacity;
    let mut entries = Vec::new();
    for verification in snapshot.verifications.iter().rev() {
        let mut entry = verification_entry(verification, width, false);
        let height = entry.required_height();
        if height > remaining {
            if entries.is_empty() && remaining > 0 {
                entry.summary.truncate(remaining);
                entry.edit.truncate(remaining - entry.summary.len());
                entries.push(entry);
                remaining = 0;
            }
            break;
        }
        remaining -= height;
        entries.push(entry);
    }
    let recent = entries.len();
    let block = Block::default()
        .title(format!(
            " Historical verification · recent {recent}/{total} "
        ))
        .borders(Borders::ALL)
        .border_style(style::muted());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut lines = Vec::new();
    if remaining > 0 {
        lines.push(Line::from(Span::styled(
            shorten(
                if snapshot
                    .verifications
                    .iter()
                    .any(|check| check.file_baseline.is_some())
                {
                    "File baselines: Esc, then /changes --check-files --list"
                } else {
                    "Recorded results do not prove current files pass."
                },
                usize::from(inner.width),
            ),
            style::muted(),
        )));
        remaining -= 1;
    }
    for entry in entries {
        lines.extend(entry.summary);
        if remaining > 0
            && let Some(detail) = entry.task_detail
        {
            lines.push(detail);
            remaining -= 1;
        }
        if remaining > 0
            && let Some(roots) = entry.roots_detail
        {
            lines.push(roots);
            remaining -= 1;
        }
        if remaining > 0 {
            lines.push(entry.location);
            remaining -= 1;
        }
        lines.extend(entry.edit);
    }
    frame.render_widget(Paragraph::new(lines).style(style::body()), inner);
}

pub(super) fn shorten(text: &str, limit: usize) -> String {
    let text = terminal_text(text);
    shorten_by_width(text.as_ref(), limit, false)
}

fn shorten_from_end(text: &str, limit: usize) -> String {
    let text = terminal_text(text);
    shorten_by_width(text.as_ref(), limit, true)
}

fn shorten_by_width(text: &str, limit: usize, from_end: bool) -> String {
    if limit == 0 {
        return String::new();
    }
    if text.width() <= limit {
        return text.to_owned();
    }
    let available = limit - "…".width();
    let mut width = 0usize;
    let mut boundary = if from_end { text.len() } else { 0 };
    let mut graphemes = text.grapheme_indices(true);
    while let Some((index, grapheme)) = if from_end {
        graphemes.next_back()
    } else {
        graphemes.next()
    } {
        let grapheme_width = grapheme.width();
        if width + grapheme_width > available {
            break;
        }
        width += grapheme_width;
        boundary = if from_end {
            index
        } else {
            index + grapheme.len()
        };
    }
    if from_end {
        format!("…{}", &text[boundary..])
    } else {
        format!("{}…", &text[..boundary])
    }
}

fn scope_label(scope: &ChangeScope, width: u16) -> String {
    match scope {
        ChangeScope::Worktree if width >= 46 => {
            ui_text("unstaged + untracked", "未暂存和未跟踪").to_owned()
        }
        ChangeScope::Worktree => ui_text("worktree", "工作树").to_owned(),
        ChangeScope::Staged => ui_text("staged", "已暂存").to_owned(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ChangeListing;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::{Color, Modifier};
    use std::sync::Arc;

    fn text(terminal: &Terminal<TestBackend>) -> String {
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn snapshot() -> ChangesSnapshot {
        ChangesSnapshot {
            workspace_id: codepursuit_protocol::WorkspaceId::new("changes-render-root").unwrap(),
            scope: ChangeScope::Worktree,
            managed_mode: false,
            listing: Some(Arc::new(ChangeListing {
                workspace_id: codepursuit_protocol::WorkspaceId::new("changes-render-root")
                    .unwrap(),
                scope: ChangeScope::Worktree,
                base_commit: None,
                head_commit: None,
                base_ref_commit: None,
                files: vec![ChangeFile {
                    path: "src/lib.rs".to_owned(),
                    status: "M".to_owned(),
                }],
            })),
            query: String::new(),
            filter_editing: false,
            matching_files: Arc::new(vec![0]),
            selected: 0,
            list_scroll: 0,
            patch: Some(Arc::new(crate::ChangePatch {
                text: "@@ -1 +1 @@\n-old\n+new\n".to_owned(),
                omitted_bytes: 0,
            })),
            patch_scroll: 0,
            loading: false,
            error: None,
            verifications: Arc::new(Vec::new()),
        }
    }

    fn changes_screen(changes: ChangesSnapshot) -> String {
        let adapter = crate::tui::tests::adapter(&[]);
        adapter.draw().unwrap();
        let mut view = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        view.changes = Some(changes);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| super::super::Renderer::default().render(frame, &view))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(80)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn changes_first_screen_keeps_context_and_the_latest_check_at_80_by_24() {
        let mut changes = snapshot();
        let listing = Arc::make_mut(changes.listing.as_mut().unwrap());
        for path in ["src/loop.c", "notes.txt", "tests.rs"] {
            listing.files.push(ChangeFile {
                path: path.into(),
                status: "??".into(),
            });
        }
        changes.matching_files = Arc::new(vec![0, 1, 2, 3]);
        changes.patch = Some(Arc::new(ChangePatch {
            text: concat!(
                "diff --git a/src/lib.rs b/src/lib.rs\nindex a111..b111 100644\n",
                "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -3,7 +3,7 @@\n",
                " context\n \n fn total() {\n-    round_sum()\n+    sum_rounded()\n }\n \n // end\n"
            )
            .into(),
            omitted_bytes: 0,
        }));
        let root = &changes.workspace_id;
        changes.verifications = Arc::new(vec![
            recorded_check(root, "first", "failed", 7, Some("src/lib.rs")),
            recorded_check(root, "second", "passed", 0, None),
        ]);
        let screen = changes_screen(changes);
        for expected in [
            "sum_rounded()",
            "round_sum()",
            "fn total()",
            "File 1/4",
            "Git",
            "Author unknown",
            "Latest session check",
            "passed · exit 0",
            "test answer",
            "cwd=changes-render-root:.",
            "v details",
            "Current version unchecked",
            "Esc",
        ] {
            assert!(
                screen.contains(expected),
                "missing {expected:?} in {screen}"
            );
        }
        assert!(!screen.contains("failed · exit 7"));
    }

    fn file_check(
        root: &codepursuit_protocol::WorkspaceId,
        name: &str,
        path: &str,
        exit: i64,
    ) -> crate::RecordedVerification {
        let conclusion = if exit == 0 { "passed" } else { "failed" };
        let mut check = recorded_check(root, name, conclusion, exit, None);
        check.command = "/bin/sh check.sh".into();
        let version = crate::VerificationFileObservation::ReadVersion {
            read_version: "observed".into(),
        };
        check.file_baseline = Some(crate::RecordedVerificationFileBaseline {
            session_id: codepursuit_protocol::SessionId::new("billing").unwrap(),
            attempt_id: codepursuit_protocol::ModelAttemptId::new(name).unwrap(),
            effect_id: codepursuit_protocol::EffectId::new(name).unwrap(),
            files: vec![crate::RecordedVerificationFile {
                workspace_id: root.clone(),
                path: path.into(),
                before: Some(version.clone()),
                after: Some(version),
            }],
            observation_issue: None,
        });
        check
    }

    #[test]
    fn selected_baseline_warns_about_edits_during_an_exit_zero_check() {
        let mut changes = snapshot();
        let path = &selected_file(&changes).unwrap().path;
        let mut check = file_check(&changes.workspace_id, "numbers", path, 0);
        let file = &mut check.file_baseline.as_mut().unwrap().files[0];
        file.after = Some(crate::VerificationFileObservation::ReadVersion {
            read_version: "edited".into(),
        });
        changes.verifications = Arc::new(vec![check]);
        let screen = changes_screen(changes);
        assert!(screen.contains("passed · exit 0"), "{screen}");
        assert!(screen.contains("Changed during check"), "{screen}");
    }

    #[test]
    fn file_baseline_and_newer_session_check_are_distinct_at_80_by_24() {
        let mut changes = snapshot();
        let local = codepursuit_protocol::WorkspaceId::new("local").unwrap();
        let linked = codepursuit_protocol::WorkspaceId::new("linked").unwrap();
        changes.workspace_id = local.clone();
        let listing = Arc::make_mut(changes.listing.as_mut().unwrap());
        listing.workspace_id = local.clone();
        listing.files[0].path = "billing.py".into();
        let mut other_root = file_check(&linked, "linked", "billing.py", 0);
        other_root.workspace_ids = Some(vec![local.clone(), linked]);
        let other_file = file_check(&local, "tests", "test_billing.py", 0);
        for (latest, scope, cwd) in [
            (other_root, "other root", "linked"),
            (other_file, "other file", "local"),
        ] {
            changes.verifications = Arc::new(vec![
                file_check(&local, "first", "billing.py", 3),
                file_check(&local, "retry", "billing.py", 7),
                latest,
            ]);
            let screen = changes_screen(changes.clone());
            let matched = screen
                .find("failed · exit 7 · /bin/sh check.sh · cwd=local:.")
                .expect(&screen);
            let newer = screen
                .find(&format!("passed · exit 0 · /bin/sh check.sh · cwd={cwd}:."))
                .expect(&screen);
            assert!(matched < newer && !screen.contains("exit 3"), "{screen}");
            for expected in [
                "-old",
                "+new",
                "File baseline",
                "#2 in list",
                "Latest",
                scope,
                "Current version unchecked",
                "/changes --check-files --list",
                "v details",
            ] {
                assert!(
                    screen.contains(expected),
                    "missing {expected:?} in {screen}"
                );
            }
        }
    }

    #[test]
    fn file_baseline_keeps_newer_running_check_and_never_offers_a_partial_selector() {
        let mut changes = snapshot();
        let mut running = background_check("running", "no conclusion (running)", None);
        running.cwd_workspace_id = Some(changes.workspace_id.clone());
        running.workspace_ids = Some(vec![changes.workspace_id.clone()]);
        changes.verifications = Arc::new(vec![
            file_check(&changes.workspace_id, "earlier", "src/lib.rs", 0),
            running,
        ]);
        for width in [40, 72, 80] {
            let mut terminal = Terminal::new(TestBackend::new(width, 3)).unwrap();
            terminal
                .draw(|frame| render_latest_check(frame, frame.area(), &changes))
                .unwrap();
            let screen = text(&terminal);
            assert!(
                screen.contains("passed · exit 0") && screen.contains("running"),
                "{screen}"
            );
            assert!(
                screen.contains("v details") && screen.contains("Latest"),
                "{screen}"
            );
            if screen.contains("/changes") {
                assert!(screen.contains("/changes --check-files --list"), "{screen}");
            }
        }
    }

    #[test]
    fn file_baseline_follows_the_filtered_selection_and_only_latest_uses_default_comparison() {
        let mut changes = snapshot();
        let listing = Arc::make_mut(changes.listing.as_mut().unwrap());
        listing.files.push(ChangeFile {
            path: "tests/lib.rs".into(),
            status: "M".into(),
        });
        changes.verifications = Arc::new(vec![
            file_check(&changes.workspace_id, "first", "src/lib.rs", 7),
            file_check(&changes.workspace_id, "latest", "tests/lib.rs", 0),
        ]);
        changes.query = "tests".into();
        changes.matching_files = Arc::new(vec![1]);
        let screen = changes_screen(changes.clone());
        for expected in [
            "tests/lib.rs",
            "passed · exit 0",
            "Current version unchecked",
            "/changes --check-files",
            "v details",
        ] {
            assert!(screen.contains(expected), "{screen}");
        }
        assert!(
            !screen.contains("--list") && !screen.contains("exit 7"),
            "{screen}"
        );

        changes.verifications = Arc::new(vec![file_check(
            &changes.workspace_id,
            "src",
            "src/lib.rs",
            7,
        )]);
        let screen = changes_screen(changes);
        assert!(
            screen.contains("Latest session check") && screen.contains("other file"),
            "{screen}"
        );
        assert!(
            screen.contains("failed · exit 7") && !screen.contains("--check-files"),
            "{screen}"
        );
    }

    #[test]
    fn changes_keep_code_locations_and_failure_readable_with_faint_ansi_colors() {
        let mut changes = snapshot();
        changes.filter_editing = true;
        changes.patch = Some(Arc::new(ChangePatch {
            text: format!(
                "--- a/loop.c\n+++ b/loop.c\n@@ -2,2 +2,2 @@\n---i;\n+++i;\n-\told();\n+\tnew(); // {}\n",
                "0123456789".repeat(405)
            ),
            omitted_bytes: 0,
        }));
        changes.verifications = Arc::new(vec![file_check(
            &changes.workspace_id,
            "check",
            "billing.py",
            7,
        )]);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                render_changes(frame, Rect::new(0, 0, 80, 21), &changes);
                render_latest_check(frame, Rect::new(0, 21, 80, 3), &changes);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        for needle in [
            "File 1/1",
            "/ filter:",
            "Enter keep",
            "--- a/loop.c",
            "+++ b/loop.c",
            "@@ -2,2",
            "2 │ - --i;",
            "2 │ + ++i;",
            "3 │ +    new();",
            "3 │ +↳",
            "failed · exit 7",
        ] {
            let cells = buffer
                .content()
                .chunks(80)
                .flat_map(|row| row.windows(needle.width()))
                .find(|cells| cells.iter().map(|c| c.symbol()).collect::<String>() == needle)
                .unwrap_or_else(|| panic!("missing {needle}"));
            for cell in cells {
                if cell.symbol() != "│" {
                    assert_eq!(cell.fg, Color::Reset, "{needle} depends on ANSI color");
                }
            }
        }
    }

    #[test]
    fn changes_hunk_signs_survive_triple_prefixes_tabs_and_long_lines() {
        let mut changes = snapshot();
        changes.patch = Some(Arc::new(ChangePatch {
            text: format!(
                "--- a/loop.c\n+++ b/loop.c\n@@ -9,3 +32,3 @@\n---i;\n+++i;\n-\told();\n+\tnew();{}TAIL\n end\n",
                "界".repeat(1600)
            ),
            omitted_bytes: 0,
        }));
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| render_changes(frame, frame.area(), &changes))
            .unwrap();
        let patch = patch_inner(changes_patch_area(Rect::new(0, 0, 80, 24), false));
        let row = |terminal: &Terminal<TestBackend>, n: u16| {
            (patch.x..patch.right())
                .map(|x| terminal.backend().buffer()[(x, patch.y + n)].symbol())
                .collect::<String>()
        };
        assert!(row(&terminal, 0).starts_with("--- a/loop.c"));
        assert!(row(&terminal, 1).starts_with("+++ b/loop.c"));
        for (n, expected, style) in [
            (3, "9 │ - --i;", style::removed()),
            (4, "32 │ + ++i;", style::added()),
            (5, "10 │ -    old();", style::removed()),
            (6, "33 │ +    new();", style::added()),
        ] {
            let line = row(&terminal, n);
            assert!(line.contains(expected), "{line}");
            let x = line.find(if n == 3 || n == 5 { '-' } else { '+' }).unwrap();
            let x = line[..x].width() as u16;
            let buffer = terminal.backend().buffer();
            let sign = &buffer[(patch.x + x, patch.y + n)];
            assert!(sign.modifier.contains(Modifier::BOLD));
            let separator = &buffer[(patch.x + x - 2, patch.y + n)];
            assert_eq!(separator.symbol(), "│");
            assert_eq!(separator.fg, style.fg.unwrap());
        }
        for page in [1, 2] {
            changes.patch_scroll = page * usize::from(patch.height);
            terminal
                .draw(|frame| render_changes(frame, frame.area(), &changes))
                .unwrap();
            assert!(
                row(&terminal, 0).contains("33 │ +↳界"),
                "{}",
                row(&terminal, 0)
            );
        }
        changes.patch_scroll = usize::MAX;
        terminal
            .draw(|frame| render_changes(frame, frame.area(), &changes))
            .unwrap();
        assert!(text(&terminal).contains("TAIL"));
        assert!(row(&terminal, patch.height - 1).contains("34 │  end"));
    }

    #[test]
    fn initial_patch_view_starts_in_context_and_keeps_the_git_header_reachable() {
        let mut snapshot = snapshot();
        let patch = ChangePatch {
            text: "diff --git a/path b/path\nindex 00..01\n--- a/path\n+++ b/path\n@@ -90,3 +90,3 @@\n before\n-old\n+new\n after\n".into(),
            omitted_bytes: 0,
        };
        snapshot.patch = Some(Arc::new(patch));
        let body = Rect::new(0, 0, 80, 19);
        let panel = changes_patch_area(body, false);
        let mut terminal = Terminal::new(TestBackend::new(80, 19)).unwrap();
        snapshot.patch_scroll = initial_patch_scroll(&snapshot, body);
        terminal
            .draw(|frame| render_changes(frame, body, &snapshot))
            .unwrap();
        let first = text(&terminal);
        assert!(
            first.contains("before")
                && first.contains("91 │ -old")
                && first.contains("91 │ +new")
                && first.contains("after"),
            "{first}"
        );
        assert!(
            !first.contains("diff --git") && !first.contains("+++ b/path"),
            "{first}"
        );
        let limit = patch_scroll_limit(snapshot.patch.as_ref().unwrap(), panel);
        assert_eq!(snapshot.patch_scroll, limit);
        snapshot.patch_scroll = snapshot.patch_scroll.saturating_sub(patch_page_step(panel));
        terminal
            .draw(|frame| render_changes(frame, body, &snapshot))
            .unwrap();
        assert!(text(&terminal).contains("diff --git"));
    }

    #[test]
    fn blank_context_without_a_space_still_advances_both_hunk_counters() {
        // git -c diff.suppressBlankEmpty=true diff --no-index old new
        let patch = ChangePatch {
            text: "@@ -1,3 +1,3 @@\n n\n\n--- i\n+++ i\n".into(),
            omitted_bytes: 0,
        };
        let layout = patch_layout(&patch, 78);
        assert!(layout.lines[3].to_string().contains("3 │ - -- i"));
        assert!(layout.lines[4].to_string().contains("3 │ + ++ i"));
    }

    #[test]
    fn latest_check_keeps_its_own_root_exit_and_edit_when_commands_match() {
        let mut changes = snapshot();
        let other = codepursuit_protocol::WorkspaceId::new("linked").unwrap();
        let mut earlier = recorded_check(&changes.workspace_id, "first", "passed", 0, None);
        let mut latest = background_check("exited", "failed", Some(7));
        latest.cwd_workspace_id = Some(other.clone());
        latest.workspace_ids = Some(vec![other.clone()]);
        latest.subsequent_edit =
            recorded_check(&other, "edited", "failed", 7, Some("tax.c")).subsequent_edit;
        latest.command = "cargo test --package tax --all-targets".into();
        earlier.command.clone_from(&latest.command);
        changes.verifications = Arc::new(vec![earlier, latest]);
        let mut terminal = Terminal::new(TestBackend::new(80, 3)).unwrap();
        terminal
            .draw(|frame| render_latest_check(frame, frame.area(), &changes))
            .unwrap();
        let screen = text(&terminal);
        for expected in [
            "other root",
            "failed · exit 7",
            "cargo test --package tax --all-targets",
            "cwd=linked:.",
            "Edited after check: linked:tax.c",
        ] {
            assert!(screen.contains(expected), "{screen}");
        }
        assert!(!screen.contains("passed"), "{screen}");
    }

    #[test]
    fn changes_render_as_file_list_and_unified_diff() {
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        let snapshot = snapshot();
        terminal
            .draw(|frame| render_changes(frame, frame.area(), &snapshot))
            .unwrap();
        let rendered = text(&terminal);
        assert!(rendered.contains("changes-render-root"), "{rendered}");
        assert!(rendered.contains("src/lib.rs"), "{rendered}");
        assert!(rendered.contains("@@ -1 +1 @@"), "{rendered}");
        assert!(rendered.contains("+new"), "{rendered}");
    }

    #[test]
    fn changes_fit_terminal_width_and_keep_the_selected_file_visible() {
        let mut snapshot = snapshot();
        snapshot.listing = Some(Arc::new(ChangeListing {
            workspace_id: snapshot.workspace_id.clone(),
            scope: ChangeScope::Worktree,
            base_commit: None,
            head_commit: None,
            base_ref_commit: None,
            files: vec![
                ChangeFile {
                    path: "src/first.rs".to_owned(),
                    status: "M".to_owned(),
                },
                ChangeFile {
                    path: "src/selected.rs".to_owned(),
                    status: "A".to_owned(),
                },
            ],
        }));
        snapshot.matching_files = Arc::new(vec![0, 1]);
        snapshot.selected = 1;

        for (width, height) in [(80, 24), (132, 40), (200, 50)] {
            for editing in [false, true] {
                snapshot.filter_editing = editing;
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                let body = super::super::changes_layout(Rect::new(0, 0, width, height), &[]).body;
                let (list, patch) = changes_panes(body, editing);
                assert_eq!(changes_patch_area(body, editing), patch);
                assert_eq!(
                    patch_page_step(patch),
                    usize::from(patch_inner(patch).height)
                );
                if width == 80 {
                    assert_eq!(list.height, 4 + u16::from(editing));
                    assert_eq!(patch.width, 80);
                    assert_eq!(patch_inner(patch).height, if editing { 15 } else { 16 });
                } else {
                    assert_eq!(list.width, 32);
                    assert_eq!(patch.width, width - 32);
                    assert!(patch_inner(patch).width >= 80);
                }

                terminal
                    .draw(|frame| render_changes(frame, body, &snapshot))
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let selected_y = (list.y + 2 + u16::from(editing)..list.bottom() - 1)
                    .find(|y| buffer[(list.x + 1, *y)].symbol() == ">")
                    .expect("selected file marker should be visible");
                let row = (list.x + 1..list.right() - 1)
                    .map(|x| buffer[(x, selected_y)].symbol())
                    .collect::<String>();
                assert!(row.contains("src/selected.rs"), "{width} columns: {row}");
                let marker = &buffer[(list.x + 1, selected_y)];
                assert_eq!(marker.symbol(), ">");
                assert_eq!(marker.fg, Color::Reset);
                assert_eq!(marker.bg, Color::Reset);
                assert!(marker.modifier.contains(Modifier::REVERSED));
                let rendered = text(&terminal);
                assert!(rendered.contains("/ filter"), "{width} columns");
                assert!(rendered.contains("+new"), "{width} columns");
                if editing {
                    assert!(rendered.contains("Enter keep"), "{width} columns");
                }
            }
        }

        let narrow = Rect::new(0, 0, 113, 22);
        let wide = Rect::new(0, 0, 114, 22);
        assert_eq!(changes_panes(narrow, false).0.width, 113);
        assert_eq!(changes_panes(wide, false).0.width, 32);
        assert_eq!(patch_inner(changes_patch_area(wide, false)).width, 80);
    }

    #[test]
    fn resize_keeps_the_first_logical_line_and_bounds_its_wrapped_offset() {
        let patch = ChangePatch {
            text: (0..12)
                .map(|line| format!("+a{line:02}{}\n", "x".repeat(95)))
                .chain((0..6).map(|line| format!("+b{line:02}{}\n", "x".repeat(165))))
                .collect::<String>()
                + &format!("+TARGET{}\n", "T".repeat(190))
                + &"+later\n".repeat(120),
            omitted_bytes: 0,
        };
        let body =
            |width, height| super::super::changes_layout(Rect::new(0, 0, width, height), &[]).body;
        let narrow = changes_patch_area(body(80, 24), false);
        let medium = changes_patch_area(body(132, 40), false);
        let wide = changes_patch_area(body(200, 50), false);
        let narrow_layout = patch_layout(&patch, patch_inner(narrow).width);
        let medium_layout = patch_layout(&patch, patch_inner(medium).width);
        let wide_layout = patch_layout(&patch, patch_inner(wide).width);
        let line = 18;
        assert_eq!(
            [
                narrow_layout.line_offsets[line],
                medium_layout.line_offsets[line],
                wide_layout.line_offsets[line],
            ],
            [42, 36, 24]
        );
        let original = narrow_layout.line_offsets[line] + 1;
        let medium_scroll = reflow_patch_scroll(&patch, original, narrow, medium);
        let wide_scroll = reflow_patch_scroll(&patch, medium_scroll, medium, wide);
        assert_eq!(medium_scroll, 37);
        assert_eq!(wide_scroll, 25);
        assert_eq!(wide_layout.logical_line(wide_scroll), line);

        let old_numeric_clamp = original.min(patch_scroll_limit(&patch, wide));
        assert_ne!(old_numeric_clamp, wide_scroll);
        assert_ne!(wide_layout.logical_line(old_numeric_clamp), line);
        let medium_again = reflow_patch_scroll(&patch, wide_scroll, wide, medium);
        assert_eq!(
            reflow_patch_scroll(&patch, medium_again, medium, narrow),
            original
        );

        // The third wrapped row disappears at 200 columns, so keep the last
        // available row of the same logical line when the viewport widens.
        let third_row = narrow_layout.line_offsets[line] + 2;
        let bounded = reflow_patch_scroll(&patch, third_row, narrow, wide);
        assert_eq!(bounded, wide_layout.line_offsets[line] + 1);
        assert_eq!(reflow_patch_scroll(&patch, bounded, wide, narrow), original);

        let old_end = patch_scroll_limit(&patch, narrow);
        let new_end = patch_scroll_limit(&patch, wide);
        assert_eq!(reflow_patch_scroll(&patch, old_end, narrow, wide), new_end);
    }

    #[test]
    fn historical_verifications_keep_roots_and_cwd_visible_at_80_and_100_columns() {
        let primary = codepursuit_protocol::WorkspaceId::new("n22-flow-primary").unwrap();
        let linked = codepursuit_protocol::WorkspaceId::new("n22-flow-linked").unwrap();
        let mut snapshot = snapshot();
        snapshot.verifications = Arc::new(vec![
            crate::RecordedVerification {
                turn_id: codepursuit_protocol::TurnId::new("verify-primary").unwrap(),
                tool_call_id: codepursuit_protocol::ToolCallId::new("verify-primary-call").unwrap(),
                command: "cargo test".to_owned(),
                conclusion: "passed".to_owned(),
                exit_code: Some(0),
                elapsed_ms: None,
                workspace_ids: Some(vec![primary.clone(), linked.clone()]),
                cwd_workspace_id: Some(primary.clone()),
                cwd: Some(".".to_owned()),
                subsequent_edit: None,
                uncertain_edit: None,
                background: None,
                file_baseline: None,
            },
            crate::RecordedVerification {
                turn_id: codepursuit_protocol::TurnId::new("verify-linked").unwrap(),
                tool_call_id: codepursuit_protocol::ToolCallId::new("verify-linked-call").unwrap(),
                command: "cargo test".to_owned(),
                conclusion: "passed".to_owned(),
                exit_code: Some(0),
                elapsed_ms: None,
                workspace_ids: Some(vec![primary, linked.clone()]),
                cwd_workspace_id: Some(linked),
                cwd: Some("work".to_owned()),
                subsequent_edit: None,
                uncertain_edit: None,
                background: None,
                file_baseline: None,
            },
            crate::RecordedVerification {
                turn_id: codepursuit_protocol::TurnId::new("verify-old-hook").unwrap(),
                tool_call_id: codepursuit_protocol::ToolCallId::new("verify-old-hook-call")
                    .unwrap(),
                command: "cargo test".to_owned(),
                conclusion: "passed".to_owned(),
                exit_code: Some(0),
                elapsed_ms: None,
                workspace_ids: None,
                cwd_workspace_id: None,
                cwd: None,
                subsequent_edit: None,
                uncertain_edit: None,
                background: None,
                file_baseline: None,
            },
        ]);

        for width in [80, 100] {
            let mut terminal = Terminal::new(TestBackend::new(width, 14)).unwrap();
            terminal
                .draw(|frame| render_verifications(frame, frame.area(), &snapshot))
                .unwrap();
            let rendered = text(&terminal);
            assert!(
                rendered.contains("visible roots=[n22-flow-primary,n22-flow-linked]"),
                "width={width}\n{rendered}"
            );
            assert!(
                rendered.contains("cwd_workspace_id=n22-flow-primary cwd=."),
                "width={width}\n{rendered}"
            );
            assert!(
                rendered.contains("cwd_workspace_id=n22-flow-linked cwd=work"),
                "width={width}\n{rendered}"
            );
            assert!(
                rendered.contains("visible roots=[unknown]"),
                "width={width}\n{rendered}"
            );
            assert!(
                rendered.contains("cwd_workspace_id=unknown cwd=unknown"),
                "width={width}\n{rendered}"
            );
        }
    }

    fn recorded_check(
        root: &codepursuit_protocol::WorkspaceId,
        name: &str,
        conclusion: &str,
        exit_code: i64,
        edited_path: Option<&str>,
    ) -> crate::RecordedVerification {
        crate::RecordedVerification {
            turn_id: codepursuit_protocol::TurnId::new(format!("{name}-turn")).unwrap(),
            tool_call_id: codepursuit_protocol::ToolCallId::new(format!("{name}-call")).unwrap(),
            command: "test answer".to_owned(),
            conclusion: conclusion.to_owned(),
            exit_code: Some(exit_code),
            elapsed_ms: None,
            workspace_ids: Some(vec![root.clone()]),
            cwd_workspace_id: Some(root.clone()),
            cwd: Some(".".to_owned()),
            subsequent_edit: edited_path.map(|path| crate::changes::RecordedVerificationEdit {
                workspace_id: root.clone(),
                path: path.to_owned(),
                tool_call_id: codepursuit_protocol::ToolCallId::new(format!("{name}-edit"))
                    .unwrap(),
            }),
            uncertain_edit: None,
            background: None,
            file_baseline: None,
        }
    }

    fn verification_panel_rows(terminal: &Terminal<TestBackend>, panel: Rect) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        (panel.y + 1..panel.bottom() - 1)
            .map(|y| {
                (panel.x + 1..panel.right() - 1)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim()
                    .to_owned()
            })
            .collect::<Vec<_>>()
    }

    fn verification_panel_text(terminal: &Terminal<TestBackend>, panel: Rect) -> String {
        verification_panel_rows(terminal, panel).join(" ")
    }

    fn background_check(
        state: &str,
        conclusion: &str,
        exit_code: Option<i64>,
    ) -> crate::RecordedVerification {
        let root = codepursuit_protocol::WorkspaceId::new("root").unwrap();
        let mut check = recorded_check(&root, "background", conclusion, 0, None);
        check.command = "cargo test".to_owned();
        check.exit_code = exit_code;
        check.background = Some(crate::RecordedBackgroundVerification {
            argv: vec!["cargo".to_owned(), "test".to_owned()],
            task_id: Some("task-18f123456789abcd-1".to_owned()),
            attempt_id: codepursuit_protocol::ModelAttemptId::new("background-attempt").unwrap(),
            effect_id: codepursuit_protocol::EffectId::new("background-effect").unwrap(),
            state: state.to_owned(),
        });
        check
    }

    #[test]
    fn background_verification_shows_task_and_result_in_small_panels() {
        let cases = [
            ("running", "no conclusion (running)", None, "running"),
            ("exited", "passed", Some(0), "passed"),
            ("exited", "failed", Some(1), "failed"),
            ("cancelled", "no conclusion (cancelled)", None, "cancelled"),
            ("timed_out", "no conclusion (timed_out)", None, "timed out"),
            (
                "failed",
                "no conclusion (launch_failed)",
                None,
                "launch failed",
            ),
            (
                "outcome_unknown",
                "no conclusion (outcome_unknown)",
                None,
                "unknown",
            ),
            (
                "exited",
                "no conclusion (launch outcome unknown)",
                Some(0),
                "unknown",
            ),
        ];
        for (state, conclusion, exit_code, expected) in cases {
            for width in [34, 40, 80] {
                let mut snapshot = snapshot();
                snapshot.verifications =
                    Arc::new(vec![background_check(state, conclusion, exit_code)]);
                let area = Rect::new(0, 0, width, 16);
                let layout = super::super::changes_layout(area, &snapshot.verifications);
                let panel = layout.verification.unwrap();
                let mut terminal = Terminal::new(TestBackend::new(width, 16)).unwrap();
                terminal
                    .draw(|frame| {
                        render_changes(frame, layout.body, &snapshot);
                        render_verifications(frame, panel, &snapshot);
                    })
                    .unwrap();
                let rendered = verification_panel_text(&terminal, panel);
                assert!(rendered.contains(expected), "{state}, {width}: {rendered}");
                assert!(
                    rendered.contains("cargo test"),
                    "{state}, {width}: {rendered}"
                );
                assert!(
                    rendered.contains("task-18f123456789abcd-1"),
                    "{state}, {width}: {rendered}"
                );
                assert!(!rendered.contains("exit ?"), "{state}, {width}: {rendered}");
                if conclusion.contains("launch outcome unknown") {
                    assert!(!rendered.contains("passed"), "{state}, {width}: {rendered}");
                }
                let screen = text(&terminal);
                assert!(screen.contains("@@ -1 +1 @@"), "{state}, {width}: {screen}");
            }
        }
    }

    #[test]
    fn background_verification_keeps_command_and_task_visible_at_40_columns() {
        let mut check = background_check("running", "no conclusion (running)", None);
        let root = codepursuit_protocol::WorkspaceId::new("root").unwrap();
        let edit = |path: &str| crate::RecordedVerificationEdit {
            workspace_id: root.clone(),
            path: path.to_owned(),
            tool_call_id: codepursuit_protocol::ToolCallId::new(format!("edit-{path}")).unwrap(),
        };
        check.subsequent_edit = Some(edit("known.rs"));
        check.uncertain_edit = Some(edit("maybe.rs"));

        for (width, height) in [(40, 16), (40, 24), (80, 16)] {
            let mut snapshot = snapshot();
            snapshot.verifications = Arc::new(vec![check.clone()]);
            let area = Rect::new(0, 0, width, height);
            let layout = super::super::changes_layout(area, &snapshot.verifications);
            assert!(layout.body.height >= 8, "{width}x{height}");
            let panel = layout.verification.unwrap();
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| {
                    render_changes(frame, layout.body, &snapshot);
                    render_verifications(frame, panel, &snapshot);
                })
                .unwrap();
            let rows = verification_panel_rows(&terminal, panel);
            let rendered = rows.join(" ");
            assert!(rendered.contains("running"), "{width}x{height}: {rows:?}");
            assert!(
                rendered.contains("cargo test"),
                "{width}x{height}: {rows:?}"
            );
            assert!(
                rendered.contains("task-18f123456789abcd-1"),
                "{width}x{height}: {rows:?}"
            );
            assert!(rendered.contains("known.rs"), "{width}x{height}: {rows:?}");
            assert!(rendered.contains("maybe.rs"), "{width}x{height}: {rows:?}");
            assert!(
                text(&terminal).contains("@@ -1 +1 @@"),
                "{width}x{height}: {rows:?}"
            );
            if width == 80 {
                assert!(
                    rows.iter().any(|row| row.contains("running")
                        && row.contains("cargo test")
                        && row.contains("task-18f123456789abcd-1")
                        && row.contains("cwd=root:.")),
                    "{rows:?}"
                );
            }
        }
    }

    #[test]
    fn background_history_distinguishes_known_and_uncertain_edits() {
        let mut check = background_check("cancelled", "no conclusion (cancelled)", None);
        let root = codepursuit_protocol::WorkspaceId::new("root").unwrap();
        let edit = |path: &str| crate::RecordedVerificationEdit {
            workspace_id: root.clone(),
            path: path.to_owned(),
            tool_call_id: codepursuit_protocol::ToolCallId::new(format!("edit-{path}")).unwrap(),
        };
        check.subsequent_edit = Some(edit("known.rs"));
        check.uncertain_edit = Some(edit("maybe.rs"));

        for width in [34, 80] {
            let mut snapshot = snapshot();
            snapshot.verifications = Arc::new(vec![check.clone()]);
            let area = Rect::new(0, 0, width, 16);
            let layout = super::super::changes_layout(area, &snapshot.verifications);
            let panel = layout.verification.unwrap();
            let mut terminal = Terminal::new(TestBackend::new(width, 16)).unwrap();
            terminal
                .draw(|frame| render_verifications(frame, panel, &snapshot))
                .unwrap();
            let rendered = verification_panel_text(&terminal, panel);
            assert!(rendered.contains("task-18f123456789abcd-1"), "{rendered}");
            if width == 34 {
                assert!(rendered.contains("Edit: root:known.rs"), "{rendered}");
                assert!(
                    rendered.contains("Order unknown: root:maybe.rs"),
                    "{rendered}"
                );
            } else {
                assert!(
                    rendered.contains("Edited after check: root:known.rs"),
                    "{rendered}"
                );
                assert!(
                    rendered.contains(
                        "Possible managed edit may overlap or follow check: root:maybe.rs"
                    ),
                    "{rendered}"
                );
            }
        }
    }

    #[test]
    fn background_launch_without_a_task_is_shown_as_a_launch_failure() {
        let mut check = background_check("launch_failed", "no conclusion (launch_failed)", None);
        check.background.as_mut().unwrap().task_id = None;
        let mut snapshot = snapshot();
        snapshot.verifications = Arc::new(vec![check]);
        let area = Rect::new(0, 0, 80, 16);
        let layout = super::super::changes_layout(area, &snapshot.verifications);
        let panel = layout.verification.unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
        terminal
            .draw(|frame| render_verifications(frame, panel, &snapshot))
            .unwrap();
        let rendered = verification_panel_text(&terminal, panel);
        assert!(rendered.contains("launch failed"), "{rendered}");
        assert!(rendered.contains("task not created"), "{rendered}");
    }

    #[test]
    fn historical_verifications_show_the_edit_with_both_results_at_terminal_widths() {
        let root = codepursuit_protocol::WorkspaceId::new("verification-history-root").unwrap();
        let mut snapshot = snapshot();
        snapshot.verifications = Arc::new(vec![
            recorded_check(&root, "original", "passed", 0, Some("answer file.txt")),
            recorded_check(&root, "recheck", "failed", 1, None),
        ]);

        for width in [40, 60, 80, 100] {
            let area = Rect::new(0, 0, width, 24);
            let layout = super::super::changes_layout(area, &snapshot.verifications);
            let panel = layout.verification.unwrap();
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
            terminal
                .draw(|frame| {
                    render_changes(frame, layout.body, &snapshot);
                    render_verifications(frame, panel, &snapshot);
                })
                .unwrap();
            let rendered = verification_panel_text(&terminal, panel);
            let roots = if width >= 60 {
                "visible roots=[verification-history-root]"
            } else {
                "roots=verification-history-root"
            };
            assert_eq!(
                rendered.matches(roots).count(),
                2,
                "width={width}\n{rendered}"
            );
            let failed = rendered.find("failed · exit 1").expect(&rendered);
            let passed = rendered.find("passed · exit 0").expect(&rendered);
            let edit_label = match width {
                40 => "Edit: verification-",
                60 => "Edit: verification-history-root:answer file.txt",
                _ => "Edited after check: verification-history-root:answer file.txt",
            };
            let edited = rendered.find(edit_label).expect(&rendered);
            assert!(
                failed < passed && passed < edited,
                "width={width}\n{rendered}"
            );
            let edit_prefix = if width >= 80 {
                "Edited after check:"
            } else {
                "Edit:"
            };
            assert_eq!(rendered.matches(edit_prefix).count(), 1);
            assert!(rendered[edited..].contains("answer file.txt"), "{rendered}");
            assert!(text(&terminal).contains("+new"), "width={width}");
        }
    }

    #[test]
    fn historical_verifications_compact_the_latest_long_edit_in_a_small_panel() {
        let root = codepursuit_protocol::WorkspaceId::new("verification-history-root").unwrap();
        let path = format!("{}check.txt", "nested/".repeat(35));
        let mut snapshot = snapshot();
        snapshot.verifications = Arc::new(vec![recorded_check(
            &root,
            "long-edit",
            "passed",
            0,
            Some(&path),
        )]);

        for width in [34, 60] {
            let area = Rect::new(0, 0, width, 16);
            let layout = super::super::changes_layout(area, &snapshot.verifications);
            let panel = layout.verification.unwrap();
            assert_eq!(layout.body.height, 8);
            assert_eq!(panel.height, 6);
            let mut terminal = Terminal::new(TestBackend::new(width, 16)).unwrap();
            terminal
                .draw(|frame| render_verifications(frame, panel, &snapshot))
                .unwrap();
            let rendered = verification_panel_text(&terminal, panel);
            assert!(
                rendered.contains("passed · exit 0"),
                "width={width}\n{rendered}"
            );
            assert!(
                rendered.contains("Edit: verification-history-root"),
                "width={width}\n{rendered}"
            );
            assert!(rendered.contains('…'), "width={width}\n{rendered}");
            assert!(rendered.contains("check.txt"), "width={width}\n{rendered}");
            if width == 60 {
                assert!(text(&terminal).contains("recent 1/1"));
            }
        }
    }

    #[test]
    fn historical_verifications_keep_both_results_and_the_edit_at_80_by_16() {
        let root = codepursuit_protocol::WorkspaceId::new("verification-history-root").unwrap();
        let mut snapshot = snapshot();
        snapshot.verifications = Arc::new(vec![
            recorded_check(&root, "original", "passed", 0, Some("answer file.txt")),
            recorded_check(&root, "recheck", "failed", 1, None),
        ]);
        let area = Rect::new(0, 0, 80, 16);
        let layout = super::super::changes_layout(area, &snapshot.verifications);
        let panel = layout.verification.unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
        terminal
            .draw(|frame| render_verifications(frame, panel, &snapshot))
            .unwrap();
        let rendered = verification_panel_text(&terminal, panel);
        let failed = rendered.find("failed · exit 1").expect(&rendered);
        let passed = rendered.find("passed · exit 0").expect(&rendered);
        let edited = rendered
            .find("Edited after check: verification-history-root:answer file.txt")
            .expect(&rendered);
        assert!(failed < passed && passed < edited, "{rendered}");
        assert_eq!(rendered.matches("test answer").count(), 2, "{rendered}");
        assert_eq!(
            rendered.matches("cwd=verification-history-root:.").count(),
            2,
            "{rendered}"
        );
        assert!(text(&terminal).contains("recent 2/2"));
    }

    #[test]
    fn recent_checks_keep_commands_cwds_and_long_edits_at_80_by_16() {
        let root = codepursuit_protocol::WorkspaceId::new("verification-history-root").unwrap();
        let old_path = format!("{}original-test.rs", "deep/".repeat(25));
        let mut old = recorded_check(&root, "old-long", "passed", 0, Some(&old_path));
        old.command = "cargo test".to_owned();
        old.cwd = Some("old/package".to_owned());
        let mut recent = recorded_check(&root, "new-edit", "failed", 1, Some("src/recent.rs"));
        recent.command = "cargo test".to_owned();
        recent.cwd = Some("new/package".to_owned());
        let mut snapshot = snapshot();
        snapshot.verifications = Arc::new(vec![old, recent]);
        let area = Rect::new(0, 0, 80, 16);
        let layout = super::super::changes_layout(area, &snapshot.verifications);
        let panel = layout.verification.unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
        terminal
            .draw(|frame| render_verifications(frame, panel, &snapshot))
            .unwrap();
        let rows = verification_panel_rows(&terminal, panel);
        let old_row = rows
            .iter()
            .find(|row| row.contains("passed · exit 0"))
            .unwrap();
        let recent_row = rows
            .iter()
            .find(|row| row.contains("failed · exit 1"))
            .unwrap();
        assert!(old_row.contains("cargo test"), "{rows:?}");
        assert!(
            old_row.contains("cwd=verification-history-root:old/package"),
            "{rows:?}"
        );
        assert!(recent_row.contains("cargo test"), "{rows:?}");
        assert!(
            recent_row.contains("cwd=verification-history-root:new/package"),
            "{rows:?}"
        );
        let old_edit = rows
            .iter()
            .find(|row| row.contains("original-test.rs"))
            .unwrap();
        assert!(
            old_edit.contains("Edit: verification-history-root:"),
            "{rows:?}"
        );
        assert!(old_edit.contains('…'), "{rows:?}");
        assert!(
            rows.iter()
                .any(|row| row.contains("verification-history-root:src/recent.rs")),
            "{rows:?}"
        );
        assert!(text(&terminal).contains("recent 2/2"));
    }

    #[test]
    fn additional_checks_keep_each_cwd_when_commands_match_at_80_by_24() {
        let root = codepursuit_protocol::WorkspaceId::new("workspace").unwrap();
        let checks = ["alpha", "beta", "gamma"]
            .into_iter()
            .map(|name| {
                let mut check = recorded_check(&root, name, "passed", 0, None);
                check.command = "cargo test".to_owned();
                check.cwd = Some(format!("crates/{name}"));
                check
            })
            .collect();
        let mut snapshot = snapshot();
        snapshot.verifications = Arc::new(checks);
        let area = Rect::new(0, 0, 80, 24);
        let layout = super::super::changes_layout(area, &snapshot.verifications);
        let panel = layout.verification.unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| render_verifications(frame, panel, &snapshot))
            .unwrap();
        let rows = verification_panel_rows(&terminal, panel);
        for name in ["alpha", "beta", "gamma"] {
            let cwd = format!("cwd=workspace:crates/{name}");
            let row = rows.iter().find(|row| row.contains(&cwd)).unwrap();
            assert!(
                row.contains("passed · exit 0") && row.contains("cargo test"),
                "{rows:?}"
            );
        }
        assert!(text(&terminal).contains("recent 3/3"));
    }

    #[test]
    fn long_visible_roots_do_not_displace_the_command_at_80_by_24() {
        let primary = codepursuit_protocol::WorkspaceId::new(
            "very-long-primary-workspace-identifier-for-application",
        )
        .unwrap();
        let linked = codepursuit_protocol::WorkspaceId::new(
            "very-long-linked-workspace-identifier-for-shared-library",
        )
        .unwrap();
        let mut check = recorded_check(&primary, "long-roots", "passed", 0, None);
        check.workspace_ids = Some(vec![primary, linked]);
        check.command = "cargo test".to_owned();
        check.cwd = Some("crates/backend".to_owned());
        let mut snapshot = snapshot();
        snapshot.verifications = Arc::new(vec![check]);
        let area = Rect::new(0, 0, 80, 24);
        let layout = super::super::changes_layout(area, &snapshot.verifications);
        let panel = layout.verification.unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| render_verifications(frame, panel, &snapshot))
            .unwrap();
        let rows = verification_panel_rows(&terminal, panel);
        let summary = rows
            .iter()
            .find(|row| row.contains("passed · exit 0"))
            .unwrap();
        assert!(summary.contains("cargo test"), "{rows:?}");
        assert!(
            summary.contains("cwd=") && summary.contains("crates/backend"),
            "{rows:?}"
        );
        assert!(rows.iter().any(|row| row.contains("roots=")), "{rows:?}");
    }

    #[test]
    fn narrow_verification_names_the_edited_root_and_file_in_a_linked_workspace() {
        let primary = codepursuit_protocol::WorkspaceId::new("main-app").unwrap();
        let linked = codepursuit_protocol::WorkspaceId::new("shared-library").unwrap();
        let mut check = recorded_check(
            &primary,
            "linked-edit",
            "passed",
            0,
            Some("src/answer-file.rs"),
        );
        check.workspace_ids = Some(vec![primary, linked.clone()]);
        check.subsequent_edit.as_mut().unwrap().workspace_id = linked;
        let mut snapshot = snapshot();
        snapshot.verifications = Arc::new(vec![check]);
        let area = Rect::new(0, 0, 34, 16);
        let layout = super::super::changes_layout(area, &snapshot.verifications);
        let panel = layout.verification.unwrap();
        let mut terminal = Terminal::new(TestBackend::new(34, 16)).unwrap();
        terminal
            .draw(|frame| render_verifications(frame, panel, &snapshot))
            .unwrap();
        let rendered = verification_panel_text(&terminal, panel);
        assert!(rendered.contains("passed · exit 0"), "{rendered}");
        assert!(rendered.contains("Edit: shared-library"), "{rendered}");
        assert!(rendered.contains("src/answer-file.rs"), "{rendered}");
        assert!(!rendered.contains("Edit: main-app"), "{rendered}");
    }

    #[test]
    fn filter_and_two_edited_checks_leave_a_diff_line_at_80_by_18() {
        let root = codepursuit_protocol::WorkspaceId::new("verification-history-root").unwrap();
        let mut snapshot = snapshot();
        snapshot.filter_editing = true;
        snapshot.verifications = Arc::new(vec![
            recorded_check(&root, "first", "passed", 0, Some("first.rs")),
            recorded_check(&root, "second", "failed", 1, Some("second.rs")),
        ]);
        let area = Rect::new(0, 0, 80, 18);
        let layout = super::super::changes_layout(area, &snapshot.verifications);
        assert!(layout.body.height >= 8);
        let panel = layout.verification.unwrap();
        let mut terminal = Terminal::new(TestBackend::new(80, 18)).unwrap();
        terminal
            .draw(|frame| {
                render_changes(frame, layout.body, &snapshot);
                render_verifications(frame, panel, &snapshot);
            })
            .unwrap();
        let rendered = verification_panel_text(&terminal, panel);
        assert!(rendered.contains("passed · exit 0"), "{rendered}");
        assert!(rendered.contains("failed · exit 1"), "{rendered}");
        assert!(
            rendered.contains("verification-history-root:first.rs"),
            "{rendered}"
        );
        assert!(
            rendered.contains("verification-history-root:second.rs"),
            "{rendered}"
        );
        assert!(text(&terminal).contains("@@ -1 +1 @@"));
    }

    #[test]
    fn historical_verifications_show_escaped_edit_paths_on_one_line() {
        let root = codepursuit_protocol::WorkspaceId::new("verification-history-root").unwrap();
        let mut snapshot = snapshot();
        snapshot.verifications = Arc::new(vec![recorded_check(
            &root,
            "escaped-edit",
            "passed",
            0,
            Some("answer\n\tfile.txt"),
        )]);
        let edit = snapshot.verifications[0].subsequent_edit.as_ref().unwrap();
        let label = edit.label();
        assert!(!label.contains(['\n', '\t']), "{label:?}");
        assert!(label.contains("answer") && label.contains("file.txt"));

        let area = Rect::new(0, 0, 100, 24);
        let layout = super::super::changes_layout(area, &snapshot.verifications);
        let panel = layout.verification.unwrap();
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal
            .draw(|frame| render_verifications(frame, panel, &snapshot))
            .unwrap();
        let rendered = verification_panel_text(&terminal, panel);
        assert!(rendered.contains(&label), "{rendered}");
    }

    #[test]
    fn changes_stay_usable_in_a_narrow_terminal() {
        let mut terminal = Terminal::new(TestBackend::new(34, 10)).unwrap();
        let snapshot = snapshot();
        terminal
            .draw(|frame| render_changes(frame, frame.area(), &snapshot))
            .unwrap();
        let rendered = text(&terminal);
        assert!(rendered.contains("src/lib.rs"), "{rendered}");
        assert!(rendered.contains("Git"), "{rendered}");
        assert!(rendered.contains("m: History"), "{rendered}");
    }

    #[test]
    fn narrow_changes_view_keeps_scope_and_workspace_identity_visible() {
        let mut terminal = Terminal::new(TestBackend::new(34, 10)).unwrap();
        let mut snapshot = snapshot();
        snapshot.scope = ChangeScope::Staged;
        terminal
            .draw(|frame| render_changes(frame, frame.area(), &snapshot))
            .unwrap();
        let rendered = text(&terminal);
        assert!(rendered.contains("changes-render-root"), "{rendered}");
        assert!(rendered.contains("staged"), "{rendered}");
    }

    #[test]
    fn multiline_diff_can_display_its_end_beyond_u16_rows() {
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        let mut snapshot = snapshot();
        snapshot.patch = Some(Arc::new(crate::ChangePatch {
            text: "+\n".repeat(66_000) + "+last line\n",
            omitted_bytes: 0,
        }));
        snapshot.patch_scroll = usize::MAX;
        terminal
            .draw(|frame| render_changes(frame, frame.area(), &snapshot))
            .unwrap();
        assert!(text(&terminal).contains("+last line"));
    }

    #[test]
    fn file_list_keeps_one_row_per_path() {
        let mut terminal = Terminal::new(TestBackend::new(132, 10)).unwrap();
        let mut snapshot = snapshot();
        snapshot.listing = Some(Arc::new(ChangeListing {
            workspace_id: codepursuit_protocol::WorkspaceId::new("changes-render-root").unwrap(),
            scope: ChangeScope::Worktree,
            base_commit: None,
            head_commit: None,
            base_ref_commit: None,
            files: vec![
                ChangeFile {
                    path: "a/really/long/path/that/should/not/wrap/into/the/next/file.rs"
                        .to_owned(),
                    status: "M".to_owned(),
                },
                ChangeFile {
                    path: "next.rs".to_owned(),
                    status: "??".to_owned(),
                },
            ],
        }));
        snapshot.matching_files = Arc::new(vec![0, 1]);
        terminal
            .draw(|frame| render_changes(frame, frame.area(), &snapshot))
            .unwrap();
        assert!(text(&terminal).contains("next.rs"));
    }

    #[test]
    fn filtered_list_maps_selection_to_the_original_file_and_shows_filter_status() {
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        let mut snapshot = snapshot();
        snapshot.listing = Some(Arc::new(ChangeListing {
            workspace_id: codepursuit_protocol::WorkspaceId::new("changes-render-root").unwrap(),
            scope: ChangeScope::Worktree,
            base_commit: None,
            head_commit: None,
            base_ref_commit: None,
            files: vec![
                ChangeFile {
                    path: "unselected.rs".to_owned(),
                    status: "M".to_owned(),
                },
                ChangeFile {
                    path: "src/selected.rs".to_owned(),
                    status: "A".to_owned(),
                },
            ],
        }));
        snapshot.query = "selected".to_owned();
        snapshot.filter_editing = true;
        snapshot.matching_files = Arc::new(vec![1]);
        snapshot.patch = Some(Arc::new(crate::ChangePatch {
            text: "@@ selected diff @@\n+selected\n".to_owned(),
            omitted_bytes: 0,
        }));
        terminal
            .draw(|frame| render_changes(frame, frame.area(), &snapshot))
            .unwrap();
        let rendered = text(&terminal);
        assert!(rendered.contains("src/selected.rs"), "{rendered}");
        assert!(
            rendered.contains("Git · unstaged + untracked · src/selected.rs · m: History"),
            "{rendered}"
        );
        assert!(rendered.contains("/ filter"), "{rendered}");
        assert!(rendered.contains("selected"), "{rendered}");
        assert!(rendered.contains("1/2 files"), "{rendered}");
        assert!(rendered.contains("Enter keep"), "{rendered}");
        assert!(rendered.contains("Esc clear"), "{rendered}");
        assert!(!rendered.contains("Git · unselected.rs"), "{rendered}");
    }

    #[test]
    fn empty_filter_match_hides_a_previous_diff() {
        let mut terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        let mut snapshot = snapshot();
        snapshot.query = "missing".to_owned();
        snapshot.matching_files = Arc::new(Vec::new());
        snapshot.patch = Some(Arc::new(crate::ChangePatch {
            text: "@@ stale diff @@\n+stale\n".to_owned(),
            omitted_bytes: 0,
        }));
        terminal
            .draw(|frame| render_changes(frame, frame.area(), &snapshot))
            .unwrap();
        let rendered = text(&terminal);
        assert!(rendered.contains("No matching files"), "{rendered}");
        assert!(!rendered.contains("stale diff"), "{rendered}");
        assert!(!rendered.contains("+stale"), "{rendered}");
    }

    #[test]
    fn narrow_editing_filter_keeps_count_and_controls_visible() {
        let mut terminal = Terminal::new(TestBackend::new(34, 10)).unwrap();
        let mut snapshot = snapshot();
        snapshot.listing = Some(Arc::new(ChangeListing {
            workspace_id: codepursuit_protocol::WorkspaceId::new("changes-render-root").unwrap(),
            scope: ChangeScope::Worktree,
            base_commit: None,
            head_commit: None,
            base_ref_commit: None,
            files: vec![
                ChangeFile {
                    path: "one.rs".to_owned(),
                    status: "M".to_owned(),
                },
                ChangeFile {
                    path: "two.rs".to_owned(),
                    status: "M".to_owned(),
                },
            ],
        }));
        snapshot.query = "a-very-long-filter".to_owned();
        snapshot.filter_editing = true;
        snapshot.matching_files = Arc::new(vec![1]);
        terminal
            .draw(|frame| render_changes(frame, frame.area(), &snapshot))
            .unwrap();
        let rendered = text(&terminal);
        assert!(rendered.contains("1/2 files"), "{rendered}");
        assert!(rendered.contains("Enter keep"), "{rendered}");
        assert!(rendered.contains("Esc clear"), "{rendered}");
        assert!(rendered.contains("filter"), "{rendered}");
    }

    #[test]
    fn narrow_filter_truncation_preserves_unicode_columns_and_graphemes() {
        let query = "界界界界e\u{301}x";
        assert_eq!(shorten(query, 0), "");
        assert_eq!(shorten_from_end(query, 0), "");
        assert_eq!(shorten("\u{301}", 0), "");
        assert_eq!(shorten(query, 1), "…");
        assert_eq!(shorten_from_end(query, 1), "…");
        assert_eq!(shorten(query, 9), "界界界界…");
        assert_eq!(shorten_from_end(query, 9), "…界界界e\u{301}x");
    }
}
