mod reader;
use super::RenderSnapshot;
use super::detail;
use crate::input::{chinese_ui, ui_text};
use crate::terminal_text::{single_line_terminal_text, terminal_text};
use crate::tui::style;
use crate::{ProductView, ProductViewContent, ProductViewItem, ToolViewState};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
pub(in crate::tui) use reader::{Reader, Target};
use regex::{Regex, RegexBuilder};
use std::sync::Arc;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The searchable view owns a small, display-oriented cache separate from the
/// transcript cache.  A document is projected only when its durable view item
/// changes; changing the query only rescans the already projected documents.
#[derive(Default)]
pub(super) struct SearchRenderer {
    session_id: String,
    documents: Vec<SearchDocument>,
    query: String,
    matcher: Option<Regex>,
    query_error: Option<String>,
    hits: Arc<[SearchHit]>,
    messages: Arc<[reader::Message]>,
    #[cfg(test)]
    match_scan_count: usize,
}

struct SearchDocument {
    updated_at: u64,
    tool_state: Option<ToolViewState>,
    label: String,
    lines: Arc<[String]>,
    matches: Vec<SearchMatch>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SearchMatch {
    line: usize,
    start: usize,
    end: usize,
}

#[derive(Clone, Copy)]
struct SearchHit {
    document: usize,
    line: usize,
    start: usize,
    end: usize,
}

impl SearchRenderer {
    pub(super) fn render(&mut self, frame: &mut Frame<'_>, area: Rect, snapshot: &RenderSnapshot) {
        let search = snapshot.search.as_ref().expect("search panel is open");
        if area.width == 0 || area.height == 0 {
            return;
        }

        self.sync(&snapshot.view, &search.query);

        let title = Block::default()
            .title(ui_text(" Conversation search ", " 搜索会话 "))
            .borders(Borders::ALL)
            .border_style(style::focus());
        let inner = title.inner(area);
        frame.render_widget(title, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        let footer_height = usize::from(inner.height > 1) as u16;
        let [header_area, body_area, footer_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(footer_height),
        ])
        .areas(inner);

        self.render_header(frame, header_area, search.query.as_str(), search.selection);

        if self.hits.is_empty() {
            let body = if search.query.is_empty() {
                Text::from(vec![Line::from(Span::styled(
                    ui_text(
                        "  Enter a literal query; matching is case-insensitive.",
                        "  按原文搜索，不区分大小写。",
                    ),
                    style::body(),
                ))])
            } else if let Some(error) = &self.query_error {
                Text::from(vec![Line::from(Span::styled(
                    format!("  Search unavailable: {}", terminal_text(error)),
                    style::error(),
                ))])
            } else {
                Text::from(vec![Line::from(Span::styled(
                    ui_text("  No matches", "  没有匹配项"),
                    style::error(),
                ))])
            };
            frame.render_widget(Paragraph::new(body).wrap(Wrap { trim: false }), body_area);
        } else {
            self.render_hit(frame, body_area, search.selection, search.scroll, snapshot);
        }

        if footer_area.height > 0 {
            let footer = Line::from(vec![
                Span::styled(" Enter", style::emphasis()),
                Span::raw(ui_text(" read · ", " 回读 · ")),
                Span::styled("↑↓", style::emphasis()),
                Span::raw(ui_text(" hits · ", " 切换结果 · ")),
                Span::raw(if footer_area.width >= 58 {
                    ui_text("PgUp/PgDn context · ", "PgUp/PgDn 上下文 · ")
                } else {
                    ""
                }),
                Span::styled("Esc", style::emphasis()),
                Span::raw(ui_text(" close", " 关闭")),
            ]);
            frame.render_widget(Paragraph::new(footer), footer_area);
        }
    }

    fn render_header(&self, frame: &mut Frame<'_>, area: Rect, query: &str, selection: isize) {
        if query.is_empty() {
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(ui_text("  Type to search", "  输入搜索词"), style::focus()),
                    Span::styled(
                        ui_text(
                            " · saved conversation and retained public Tool details",
                            " · 已保存的对话和保留的工具详情",
                        ),
                        style::muted(),
                    ),
                ])),
                area,
            );
            frame.set_cursor_position((area.x + 2.min(area.width.saturating_sub(1)), area.y));
            return;
        }

        let count = self.hits.len();
        let selected = if count == 0 {
            0
        } else {
            selection_index(selection, count) + 1
        };
        let count_label = if self.query_error.is_some() {
            ui_text("! query error", "! 搜索失败").to_owned()
        } else if chinese_ui() {
            format!("{selected}/{count} 处")
        } else {
            format!(
                "{count} {} · {selected}/{count}",
                if count == 1 { "match" } else { "matches" }
            )
        };
        let count_width = UnicodeWidthStr::width(count_label.as_str()) as u16 + 1;
        let count_width = count_width.min(area.width.saturating_sub(1));
        let [query_area, count_area] =
            Layout::horizontal([Constraint::Min(1), Constraint::Length(count_width)]).areas(area);
        let query_width = query_area.width as usize;
        let query_text = query_tail(query, query_width);
        let query_line = Line::from(Span::styled(
            query_text,
            style::body().add_modifier(Modifier::BOLD),
        ));
        let column = query_line.width().min(query_width.saturating_sub(1)) as u16;
        frame.render_widget(Paragraph::new(query_line), query_area);
        frame.set_cursor_position((query_area.x + column, query_area.y));
        if count_area.width > 0 {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    count_label,
                    if self.query_error.is_some() || count == 0 {
                        style::error()
                    } else {
                        style::success()
                    },
                )))
                .alignment(Alignment::Right),
                count_area,
            );
        }
    }

    fn sync(&mut self, view: &ProductView, query: &str) {
        if self.session_id != view.session_id.as_str() {
            self.session_id = view.session_id.as_str().to_owned();
            self.documents.clear();
            self.hits = Arc::default();
            self.messages = Arc::default();
        }

        let query_changed = self.query != query;
        if query_changed {
            self.query = query.to_owned();
            let (matcher, error) = build_matcher(query);
            self.matcher = matcher;
            self.query_error = error;
        }

        let mut changed = false;
        for (index, item) in view.items.iter().enumerate() {
            let unchanged = self.documents.get(index).is_some_and(|document| {
                document.updated_at == item.updated_at && document.tool_state == tool_state(item)
            });
            if !unchanged {
                let mut document = project_document(item);
                if !query_changed {
                    self.update_matches(&mut document);
                }
                if index == self.documents.len() {
                    self.documents.push(document);
                } else {
                    self.documents[index] = document;
                }
                changed = true;
            }
        }

        if changed {
            self.messages = self
                .documents
                .iter()
                .map(|doc| reader::Message {
                    label: doc.label.clone(),
                    lines: doc.lines.clone(),
                })
                .collect();
        }
        if query_changed {
            let matcher = self.matcher.clone();
            for document in &mut self.documents {
                #[cfg(test)]
                if matcher.is_some() {
                    self.match_scan_count += 1;
                }
                update_matches(document, matcher.as_ref());
            }
            self.rebuild_hits();
        } else if changed {
            // New or durably updated items were matched above.  Rebuilding the
            // flat hit list is cheap and does not reread historical text.
            self.rebuild_hits();
        }
    }

    fn render_hit(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        selection: isize,
        scroll: isize,
        snapshot: &RenderSnapshot,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let selected_index = selection_index(selection, self.hits.len());
        let hit = self.hits[selected_index];
        let document = &self.documents[hit.document];
        let meta = Line::from(vec![
            Span::styled(
                format!("  {}", terminal_text(&document.label)),
                style::body().add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    " · {} {}/{} · {} {}/{} · {} {}/{}",
                    ui_text("item", "条目"),
                    hit.document + 1,
                    snapshot.view.items.len(),
                    ui_text("line", "行"),
                    hit.line + 1,
                    document.lines.len(),
                    ui_text("match", "匹配"),
                    selected_index + 1,
                    self.hits.len()
                ),
                style::muted(),
            ),
        ]);

        let meta_height = u16::from(area.height > 1);
        let [meta_area, preview_area] =
            Layout::vertical([Constraint::Length(meta_height), Constraint::Min(0)]).areas(area);
        if meta_area.height > 0 {
            frame.render_widget(Paragraph::new(meta), meta_area);
        }
        if preview_area.height == 0 {
            return;
        }

        // Search scroll is a signed displacement in logical source lines from
        // the selected hit.  We deliberately keep it as usize/isize here and
        // slice the visible window before handing rows to ratatui; no u16
        // scroll conversion can truncate a 65k+ line document.
        let target_line = context_line(&document.lines, hit.line, scroll);
        let (start, end, before) = preview_window(document, hit, target_line, preview_area);
        if snapshot
            .search
            .as_ref()
            .is_some_and(|search| search.result_focus)
        {
            frame.set_cursor_position((preview_area.x, preview_area.y + before));
        }
        let line_number_width = document.lines.len().to_string().len();
        let lines = (start..end)
            .map(|line_index| {
                highlighted_line(
                    document,
                    hit.document,
                    line_index,
                    hit,
                    line_number_width,
                    preview_area.width,
                )
            })
            .collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
            preview_area,
        );
    }

    fn rebuild_hits(&mut self) {
        let mut hits = Vec::new();
        for (document, content) in self.documents.iter().enumerate() {
            hits.extend(content.matches.iter().map(|matched| SearchHit {
                document,
                line: matched.line,
                start: matched.start,
                end: matched.end,
            }));
        }
        self.hits = hits.into();
    }

    fn update_matches(&mut self, document: &mut SearchDocument) {
        #[cfg(test)]
        if self.matcher.is_some() {
            self.match_scan_count += 1;
        }
        update_matches(document, self.matcher.as_ref());
    }
}

fn tool_state(item: &ProductViewItem) -> Option<ToolViewState> {
    match &item.content {
        ProductViewContent::Tool(tool) => Some(tool.state),
        _ => None,
    }
}

fn project_document(item: &ProductViewItem) -> SearchDocument {
    let (label, lines) = match &item.content {
        ProductViewContent::User {
            text, attachments, ..
        } => {
            let mut lines = display_text_lines(text);
            for attachment in attachments {
                lines.extend(display_text_lines(&format!(
                    "📎 {} · {} · {} B",
                    attachment.path, attachment.media_type, attachment.size_bytes
                )));
            }
            ("You".to_owned(), lines)
        }
        ProductViewContent::Assistant { text, .. } => {
            ("CodePursuit".to_owned(), display_text_lines(text))
        }
        ProductViewContent::ProviderObservation {
            turn_id,
            attempt_id,
            items,
            omitted_items,
            omitted_bytes,
        } => {
            let mut lines = vec![format!(
                "Turn: {} · attempt: {}",
                turn_id.as_str(),
                attempt_id.as_str()
            )];
            lines.extend(items.iter().map(|item| {
                format!(
                    "Item: {} · {} of {} bytes retained{}",
                    item.assistant_item_id.as_str(),
                    item.retained_bytes,
                    item.observed_bytes,
                    if item.truncated { " (truncated)" } else { "" }
                )
            }));
            if *omitted_items > 0 {
                lines.push(format!(
                    "{omitted_items} items omitted ({omitted_bytes} bytes)"
                ));
            }
            (
                "Unfinished provider output".to_owned(),
                lines
                    .into_iter()
                    .flat_map(|line| display_text_lines(&line))
                    .collect(),
            )
        }
        ProductViewContent::Tool(tool) => {
            let lines = detail::tool_inspector_lines(tool, None, &[])
                .into_iter()
                .map(|line| display_line(&line.to_string()))
                .collect();
            (display_line(&tool.operation), lines)
        }
        ProductViewContent::ToolRejected {
            operation,
            arguments,
            message,
            ..
        } => {
            let mut lines = Vec::new();
            lines.extend(display_text_lines(&format!("Operation: {operation}")));
            lines.extend(display_text_lines(&format!("Arguments: {arguments}")));
            lines.extend(display_text_lines(&format!("Error: {message}")));
            (format!("{operation} · rejected"), lines)
        }
        ProductViewContent::LocalShell(shell) => {
            let mut lines = display_text_lines(&shell.command.replace(['\n', '\t'], " "));
            lines.extend(
                crate::tool_output::local_shell_preview(shell.outcome, shell.result.as_ref())
                    .iter()
                    .flat_map(|line| display_text_lines(line)),
            );
            (
                format!(
                    "! {} · local shell",
                    display_line(&shell.command.replace(['\n', '\t'], " "))
                ),
                lines,
            )
        }
        ProductViewContent::ContextSummary {
            covered_ledger_entries,
            text,
            ..
        } => (
            format!("Context · {covered_ledger_entries} entries"),
            display_text_lines(text),
        ),
        ProductViewContent::Review(review) => {
            let mut lines = Vec::new();
            let base = if review.resolved_head.is_some() {
                String::new()
            } else {
                format!(
                    "\nBase: {}",
                    review.resolved_base.as_deref().unwrap_or("none")
                )
            };
            lines.extend(display_text_lines(&format!(
                "State: {:?}\nScope: {}\nTarget: {}{}\nPaths: {}\nChild: {}\nProvider/model: {}/{}\nTask: {}",
                review.state,
                review.scope,
                review.target,
                base,
                review.selected_paths.join(", "),
                review.child_session_id.as_str(),
                review.provider,
                review.model,
                review.task,
            )));
            if let Some(result) = &review.result {
                lines.extend(display_text_lines(result.content().as_str()));
            }
            ("Review".to_owned(), lines)
        }
    };
    SearchDocument {
        updated_at: item.updated_at,
        tool_state: tool_state(item),
        label,
        lines: lines.into(),
        matches: Vec::new(),
    }
}

/// The line interface searches the same public projection as Ctrl+F. Keep only
/// the latest matching lines, once each, and present them in reading order.
pub(crate) fn search_lines(view: &ProductView, query: &str) -> Vec<String> {
    const LIMIT: usize = 20;
    let (matcher, error) = build_matcher(query);
    let Some(matcher) = matcher else {
        return vec![match error {
            Some(reason) => format!(
                "{} {}",
                ui_text("Search unavailable:", "无法搜索"),
                single_line_terminal_text(&reason)
            ),
            None => ui_text("Usage: /search TEXT", "用法 /search 搜索词").to_owned(),
        }];
    };
    let mut rows = Vec::new();
    'items: for (item, source) in view.items.iter().enumerate().rev() {
        let document = project_document(source);
        for (index, text) in document.lines.iter().enumerate().rev() {
            let Some(hit) = matcher.find(text) else {
                continue;
            };
            if rows.len() == LIMIT {
                rows.push(ui_text("Showing the last 20 matching lines. Narrow your search to find older text.", "仅显示最后 20 个命中行。请缩小搜索范围以查找更早的文字。").to_owned());
                break 'items;
            }
            let (start, end) = horizontal_window(text, hit.start(), hit.end(), 320);
            let label = single_line_terminal_text(&document.label);
            let prefix = if start > 0 { "…" } else { "" };
            let suffix = if end < text.len() { "…" } else { "" };
            rows.push(format!(
                "[{} {} · {} · {} {}] {prefix}{}{suffix}",
                ui_text("item", "条目"),
                item + 1,
                label,
                ui_text("line", "行"),
                index + 1,
                single_line_terminal_text(&text[start..end])
            ));
        }
    }
    if rows.is_empty() {
        rows.push(ui_text("No matches", "没有匹配项").to_owned());
    }
    rows.reverse();
    rows
}

fn display_text_lines(text: &str) -> Vec<String> {
    text.split('\n').map(display_line).collect()
}

fn display_line(line: &str) -> String {
    terminal_text(line).into_owned()
}

fn query_tail(query: &str, width: usize) -> String {
    let displayed = terminal_text(query).into_owned();
    let prefix = &"  "[..width.saturating_sub(1).min(2)];
    let prefix_width = UnicodeWidthStr::width(prefix);
    let query_width = width.saturating_sub(prefix_width + 1);
    let start = if UnicodeWidthStr::width(displayed.as_str()) > query_width {
        take_width_start(displayed.as_str(), query_width.saturating_sub(1))
    } else {
        0
    };
    let clipped = start > 0;
    let mut result = String::with_capacity(displayed.len() + prefix.len() + 1);
    result.push_str(prefix);
    if clipped && query_width > 0 {
        result.push('…');
    }
    result.push_str(&displayed[start..]);
    result
}

fn build_matcher(query: &str) -> (Option<Regex>, Option<String>) {
    if query.is_empty() {
        return (None, None);
    }
    match RegexBuilder::new(&regex::escape(query))
        .case_insensitive(true)
        .build()
    {
        Ok(matcher) => (Some(matcher), None),
        Err(error) => (None, Some(error.to_string())),
    }
}

fn update_matches(document: &mut SearchDocument, matcher: Option<&Regex>) {
    document.matches.clear();
    let Some(matcher) = matcher else {
        return;
    };
    for (line, text) in document.lines.iter().enumerate() {
        document
            .matches
            .extend(matcher.find_iter(text).map(|matched| SearchMatch {
                line,
                start: matched.start(),
                end: matched.end(),
            }));
    }
}

fn selection_index(selection: isize, count: usize) -> usize {
    debug_assert!(count > 0);
    selection.rem_euclid(count as isize) as usize
}

fn offset_line(line: usize, offset: isize, line_count: usize) -> usize {
    debug_assert!(line_count > 0);
    let last = line_count - 1;
    if offset >= 0 {
        line.saturating_add(offset as usize).min(last)
    } else {
        line.saturating_sub(offset.unsigned_abs()).min(last)
    }
}

// Paging can land on a separator between sections in Tool details. Follow
// nearby text in the requested direction without crossing a whole page.
fn context_line(lines: &[String], hit: usize, scroll: isize) -> usize {
    let target = offset_line(hit, scroll, lines.len());
    if scroll == 0 || !lines[target].trim().is_empty() {
        return target;
    }
    let step = scroll.signum();
    (1..=6)
        .flat_map(|i| [i * step, -i * step])
        .map(|offset| offset_line(target, offset, lines.len()))
        .find(|&line| !lines[line].trim().is_empty())
        .unwrap_or(target)
}

fn preview_window(
    document: &SearchDocument,
    selected: SearchHit,
    target_line: usize,
    area: Rect,
) -> (usize, usize, u16) {
    let line_count = document.lines.len();
    let line_number_width = line_count.to_string().len();
    let line_height = |index| {
        Paragraph::new(highlighted_line(
            document,
            selected.document,
            index,
            selected,
            line_number_width,
            area.width,
        ))
        .wrap(Wrap { trim: false })
        .line_count(area.width)
    };
    let target_height = line_height(target_line);
    let desired_before = usize::from(area.height)
        .saturating_sub(target_height)
        .div_ceil(2);
    let mut start = target_line;
    let mut before = 0;
    while start > 0 && before < desired_before {
        let previous_height = line_height(start - 1);
        if before + previous_height > desired_before {
            break;
        }
        start -= 1;
        before += previous_height;
    }

    let mut height = 0;
    let mut end = start;
    while end < line_count && height < usize::from(area.height) {
        height += line_height(end);
        end += 1;
    }
    (start, end, before as u16)
}

fn highlighted_line(
    document: &SearchDocument,
    document_index: usize,
    line_index: usize,
    selected: SearchHit,
    line_number_width: usize,
    width: u16,
) -> Line<'static> {
    let marker = if line_index == selected.line {
        "»"
    } else {
        " "
    };
    let mut prefix = format!(
        "{marker} {:>line_number_width$} │ ",
        line_index + 1,
        line_number_width = line_number_width
    );
    let text = &document.lines[line_index];
    // Keep a selected hit visible even when a retained Tool result is one
    // very long JSON line. The search source remains complete; this is only a
    // display window around the selected UTF-8 byte range.
    let match_width = if line_index == selected.line {
        UnicodeWidthStr::width(&text[selected.start..selected.end])
    } else {
        0
    };
    if usize::from(width).saturating_sub(UnicodeWidthStr::width(prefix.as_str())) < match_width {
        prefix = format!("{marker} ");
        if usize::from(width) < UnicodeWidthStr::width(prefix.as_str()) {
            prefix = marker.to_owned();
        }
    }
    let available = usize::from(width).saturating_sub(UnicodeWidthStr::width(prefix.as_str()));
    let (range_start, range_end) = if line_index == selected.line {
        horizontal_window(text, selected.start, selected.end, available)
    } else {
        (0, text.len())
    };
    let spare = available.saturating_sub(text[range_start..range_end].width());
    let leading_ellipsis = range_start > 0 && spare > 0;
    let trailing_ellipsis = range_end < text.len() && spare > usize::from(leading_ellipsis);
    let mut spans = vec![Span::styled(
        prefix,
        if line_index == selected.line {
            style::focus()
        } else {
            style::muted()
        },
    )];
    if leading_ellipsis {
        spans.push(Span::styled("…".to_owned(), style::muted()));
    }
    let mut matches = document
        .matches
        .iter()
        .filter(|matched| {
            matched.line == line_index && matched.start < range_end && matched.end > range_start
        })
        .peekable();
    // Style whole displayed graphemes even when the literal matches only one
    // code point, e.g. the e in e + combining acute accent.
    for (offset, grapheme) in text[range_start..range_end].grapheme_indices(true) {
        let start = range_start + offset;
        let end = start + grapheme.len();
        while matches.peek().is_some_and(|matched| matched.end <= start) {
            matches.next();
        }
        let is_selected = document_index == selected.document
            && line_index == selected.line
            && selected.start < end
            && selected.end > start;
        let cell_style = if is_selected {
            style::selected().add_modifier(Modifier::BOLD)
        } else if matches.peek().is_some_and(|matched| matched.start < end) {
            style::warning().add_modifier(Modifier::UNDERLINED)
        } else {
            style::body()
        };
        if let Some(span) = spans.last_mut().filter(|span| span.style == cell_style) {
            span.content.to_mut().push_str(grapheme);
        } else {
            spans.push(Span::styled(grapheme.to_owned(), cell_style));
        }
    }
    if trailing_ellipsis {
        spans.push(Span::styled("…".to_owned(), style::muted()));
    }
    Line::from(spans)
}

fn horizontal_window(
    text: &str,
    match_start: usize,
    match_end: usize,
    available: usize,
) -> (usize, usize) {
    if UnicodeWidthStr::width(text) <= available {
        return (0, text.len());
    }
    let mut start = 0;
    let mut end = text.len();
    for (index, _) in text.grapheme_indices(true) {
        if index <= match_start {
            start = index;
        }
        if index >= match_end {
            end = index;
            break;
        }
    }
    let (match_start, match_end) = (start, end);

    let match_width = UnicodeWidthStr::width(&text[match_start..match_end]);
    if match_width >= available {
        return (
            match_start,
            match_start + take_width_end(&text[match_start..], available),
        );
    }

    // Reserve one cell for each side marker when clipped, then grow a
    // byte-aligned window around the selected match.
    let budget = available.saturating_sub(2).max(match_width);
    let before_budget = budget.saturating_sub(match_width).div_ceil(2);
    let after_budget = budget
        .saturating_sub(match_width)
        .saturating_sub(before_budget);
    let start = take_width_start(&text[..match_start], before_budget);
    let end = match_end + take_width_end(&text[match_end..], after_budget);
    (start, end)
}

fn take_width_start(text: &str, width: usize) -> usize {
    let mut used = 0;
    let mut start = text.len();
    for (index, grapheme) in text.grapheme_indices(true).rev() {
        let grapheme_width = grapheme.width();
        if used + grapheme_width > width {
            break;
        }
        used += grapheme_width;
        start = index;
    }
    start
}

fn take_width_end(text: &str, width: usize) -> usize {
    let mut used = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        let grapheme_width = grapheme.width();
        if used + grapheme_width > width {
            return index;
        }
        used += grapheme_width;
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::tests::adapter;
    use crate::{
        ProductViewContent, ProductViewItem, ToolEffectView, ToolPrincipalKindView, ToolView,
    };
    use codepursuit_protocol::{
        CanonicalToolOutcome, EffectId, EffectOutcome, EffectToolOutcome, ModelAttemptId,
        ToolCallId, ToolResult, ToolResultInjectionBoundary, ToolResultSensitivity, TurnId,
    };
    use ratatui::style::Color;

    #[test]
    fn literal_unicode_matches_use_valid_byte_offsets_and_highlight_selected_hit() {
        let document = SearchDocument {
            updated_at: 0,
            tool_state: None,
            label: "You".to_owned(),
            lines: vec!["前置 café 中间 CAFÉ 后置".to_owned()].into(),
            matches: Vec::new(),
        };
        let mut renderer = SearchRenderer::default();
        renderer.documents.push(document);
        renderer.query = "café".to_owned();
        renderer.matcher = build_matcher(&renderer.query).0;
        update_matches(&mut renderer.documents[0], renderer.matcher.as_ref());
        renderer.rebuild_hits();
        assert_eq!(renderer.hits.len(), 2);
        let first = renderer.hits[0];
        assert_eq!(
            &renderer.documents[0].lines[0][first.start..first.end],
            "café"
        );
        let line = highlighted_line(&renderer.documents[0], 0, 0, first, 1, 80);
        assert!(line.spans.iter().any(|span| {
            span.content == "café"
                && span.style.bg == Some(Color::Reset)
                && span.style.fg == Some(Color::Reset)
                && span.style.add_modifier.contains(Modifier::REVERSED)
        }));
    }

    #[test]
    fn projection_uses_full_tool_inspection_instead_of_compact_tail() {
        let mut snapshot = snapshot(&[]);
        let result = ToolResult::text(
            "first\nsecond\nthird\nfourth\nfifth\nneedle beyond the compact tail",
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        snapshot.view = std::sync::Arc::new(view_with_tool(tool(Some(result))));
        let document = project_document(&snapshot.view.items[0]);
        assert!(
            document
                .lines
                .iter()
                .any(|line| line.contains("needle beyond"))
        );
        let mut renderer = SearchRenderer::default();
        renderer.sync(&snapshot.view, "needle beyond");
        assert_eq!(renderer.hits.len(), 1);
    }

    #[test]
    fn sensitive_tool_result_bytes_are_not_projected() {
        let sensitive = ToolResult::text(
            "MUST NOT APPEAR",
            ToolResultSensitivity::Sensitive,
            ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        let view = view_with_tool(tool(Some(sensitive)));
        let document = project_document(&view.items[0]);
        let text = document.lines.join("\n");
        assert!(!text.contains("MUST NOT APPEAR"));
        let mut renderer = SearchRenderer::default();
        renderer.sync(&view, "MUST NOT APPEAR");
        assert!(renderer.hits.is_empty());
    }

    #[test]
    fn new_and_updated_durable_items_are_added_without_rescanning_unchanged_items() {
        let mut snapshot = snapshot(&["first needle", "second"]);
        let mut renderer = SearchRenderer::default();
        renderer.sync(&snapshot.view, "needle");
        assert_eq!(renderer.hits.len(), 1);
        let initial_scans = renderer.match_scan_count;
        renderer.sync(&snapshot.view, "needle");
        assert_eq!(renderer.match_scan_count, initial_scans);

        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items[1].updated_at += 1;
        let ProductViewContent::User { text, .. } = &mut view.items[1].content else {
            unreachable!();
        };
        *text = "second needle".to_owned();
        renderer.sync(&snapshot.view, "needle");
        assert_eq!(renderer.hits.len(), 2);
        assert_eq!(renderer.match_scan_count, initial_scans + 1);
    }

    #[test]
    fn durable_tool_result_update_is_projected_while_other_documents_stay_cached() {
        let mut view = view_with_tool(tool(None));
        let mut renderer = SearchRenderer::default();
        renderer.sync(&view, "durable-marker");
        let initial_scans = renderer.match_scan_count;
        let ProductViewContent::Tool(existing) = &mut view.items[0].content else {
            unreachable!();
        };
        existing.outcome = tool(Some(
            ToolResult::text(
                "durable-marker in the committed result",
                ToolResultSensitivity::Workspace,
                ToolResultInjectionBoundary::ToolOutput,
            )
            .unwrap(),
        ))
        .outcome;
        view.items[0].updated_at += 1;
        renderer.sync(&view, "durable-marker");
        assert_eq!(renderer.hits.len(), 1);
        assert_eq!(renderer.match_scan_count, initial_scans + 1);
    }

    #[test]
    fn usize_window_jumps_to_a_long_document_in_a_narrow_area() {
        let mut lines = (0..70_000)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>();
        lines[69_999] = "the final needle".to_owned();
        let document = SearchDocument {
            updated_at: 0,
            tool_state: None,
            label: "You".to_owned(),
            lines: lines.into(),
            matches: Vec::new(),
        };
        let mut renderer = SearchRenderer::default();
        renderer.documents.push(document);
        renderer.query = "needle".to_owned();
        renderer.matcher = build_matcher(&renderer.query).0;
        update_matches(&mut renderer.documents[0], renderer.matcher.as_ref());
        renderer.rebuild_hits();
        let hit = renderer.hits[0];
        let area = Rect::new(0, 0, 14, 5);
        let (start, end, _) = preview_window(&renderer.documents[0], hit, hit.line, area);
        assert!(start <= hit.line && hit.line < end);
        let line = highlighted_line(&renderer.documents[0], 0, hit.line, hit, 5, area.width);
        assert!(line.to_string().contains("needle"));
        assert_eq!(selection_index(-1, 3), 2);
        assert_eq!(offset_line(69_999, 1, 70_000), 69_999);
    }

    #[test]
    fn search_cursor_follows_visible_query_cells() {
        let mut snapshot = snapshot(&["text"]);
        let mut renderer = SearchRenderer::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();
        for (query, column) in [
            (String::new(), 3),
            ("中文e\u{301}".to_owned(), 8),
            (format!("{}中文e\u{301}", "x".repeat(55)), 22),
        ] {
            snapshot.search = Some(crate::tui::ConversationSearch {
                query,
                ..Default::default()
            });
            terminal
                .draw(|frame| renderer.render(frame, frame.area(), &snapshot))
                .unwrap();
            let cursor = terminal.get_cursor_position().unwrap();
            assert_eq!((cursor.x, cursor.y), (column, 1));
            assert!(
                !terminal
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .any(|cell| cell.symbol() == "▏")
            );
        }
    }

    #[test]
    fn panel_keeps_query_tail_count_and_selected_context_visible() {
        let mut snapshot = snapshot(&["prefix target suffix"]);
        snapshot.search = Some(crate::tui::ConversationSearch {
            query: "target".to_owned(),
            ..Default::default()
        });
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(45, 12)).unwrap();
        let mut renderer = SearchRenderer::default();
        terminal
            .draw(|frame| renderer.render(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Conversation search"), "{text}");
        assert!(text.contains("target"), "{text}");
        assert!(text.contains("1 match"), "{text}");
        assert!(text.contains("prefix target suffix"), "{text}");
    }

    #[test]
    fn wrapped_numbered_context_does_not_hide_the_selected_match() {
        let text = format!("{}target", "abcdefghijklmnopqrstuvwxyz\n".repeat(3));
        let mut snapshot = snapshot(&[&text]);
        snapshot.search = Some(crate::tui::ConversationSearch {
            query: "target".to_owned(),
            ..Default::default()
        });
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 11)).unwrap();
        let mut renderer = SearchRenderer::default();
        terminal
            .draw(|frame| renderer.render(frame, frame.area(), &snapshot))
            .unwrap();
        assert!(terminal.backend().buffer().content().iter().any(|cell| {
            cell.symbol() == "t"
                && cell.fg == Color::Reset
                && cell.bg == Color::Reset
                && cell.modifier.contains(Modifier::REVERSED)
        }));
    }

    #[test]
    fn partial_grapheme_match_keeps_the_displayed_character_intact() {
        let mut snapshot = snapshot(&["cafe\u{301}"]);
        snapshot.search = Some(crate::tui::ConversationSearch {
            query: "e".to_owned(),
            ..Default::default()
        });
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 12)).unwrap();
        let mut renderer = SearchRenderer::default();
        terminal
            .draw(|frame| renderer.render(frame, frame.area(), &snapshot))
            .unwrap();
        assert!(terminal.backend().buffer().content().iter().any(|cell| {
            cell.symbol() == "e\u{301}"
                && cell.fg == Color::Reset
                && cell.bg == Color::Reset
                && cell.modifier.contains(Modifier::REVERSED)
        }));
    }

    #[test]
    fn display_projection_never_reads_attachment_content_or_digest() {
        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items.push(ProductViewItem {
            ledger_index: 0,
            updated_at: 0,
            content: ProductViewContent::User {
                turn_id: TurnId::new("attachment-turn").unwrap(),
                text: "metadata".to_owned(),
                attachments: vec![crate::InputAttachmentView {
                    path: "notes.md".to_owned(),
                    media_type: "text/plain".to_owned(),
                    size_bytes: 12,
                    digest_sha256: "private-digest".to_owned(),
                    line_start: None,
                    line_end: None,
                    image_origin: None,
                }],
            },
        });
        let document = project_document(&view.items[0]);
        let text = document.lines.join("\n");
        assert!(text.contains("notes.md"));
        assert!(!text.contains("private-digest"));
    }

    #[test]
    fn line_search_keeps_each_matching_public_line_once_in_order() {
        let view = snapshot(&["old.*old.*\nnew.*\u{1b}[m", "unrelated"]).view;
        let rows = search_lines(&view, ".*");
        assert_eq!(rows.len(), 2);
        assert!(rows[0].ends_with("old.*old.*"));
        assert!(rows[1].contains("new.*"));
        assert!(!rows.join("").contains('\u{1b}'));
        let view = snapshot(&[&"中文\n".repeat(24)]).view;
        let rows = search_lines(&view, "中文");
        assert_eq!(rows.len(), 21);
        assert!(rows[1].contains("line 5]"));
        assert!(rows[20].contains("line 24]"));
    }

    #[test]
    fn paging_over_an_empty_inspector_separator_follows_nearby_text() {
        let lines = display_text_lines("first\nbody\n\nsecond\nbody\nbody\nbody\nbody\nmatch");
        assert_eq!(context_line(&lines, 8, -6), 1);
        assert_eq!(context_line(&lines, 8, 0), 8);
        assert_eq!(context_line(&lines, 8, -12), 0);
    }

    #[test]
    fn navigating_results_follows_the_wrapped_hit_and_editing_restores_the_query_cursor() {
        let mut snapshot =
            snapshot(&["wide 中文行 repeated words wrapped twice here\nsecond match"]);
        let search = crate::tui::ConversationSearch {
            query: "match".to_owned(),
            result_focus: true,
            ..Default::default()
        };
        snapshot.search = Some(search);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(32, 14)).unwrap();
        let mut renderer = SearchRenderer::default();
        terminal
            .draw(|frame| renderer.render(frame, frame.area(), &snapshot))
            .unwrap();
        let cursor = terminal.get_cursor_position().unwrap();
        assert!(cursor.y > 3);
        assert_eq!(
            terminal.backend().buffer()[(cursor.x, cursor.y)].symbol(),
            "»"
        );
        snapshot.search.as_mut().unwrap().insert("e");
        terminal
            .draw(|frame| renderer.render(frame, frame.area(), &snapshot))
            .unwrap();
        assert_eq!(terminal.get_cursor_position().unwrap().y, 1);
    }

    fn snapshot(messages: &[&str]) -> RenderSnapshot {
        let adapter = adapter(messages);
        adapter.draw().unwrap();
        adapter.mailbox.slot.lock().unwrap().latest.take().unwrap()
    }

    fn view_with_tool(tool: ToolView) -> ProductView {
        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items.push(ProductViewItem {
            ledger_index: 0,
            updated_at: 0,
            content: ProductViewContent::Tool(Box::new(tool)),
        });
        std::sync::Arc::try_unwrap(snapshot.view).unwrap()
    }

    fn tool(result: Option<ToolResult>) -> crate::ToolView {
        crate::ToolView {
            turn_id: TurnId::new("turn").unwrap(),
            attempt_id: ModelAttemptId::new("attempt").unwrap(),
            tool_call_id: ToolCallId::new("tool").unwrap(),
            intent_digest: "sha256:intent".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: "workspace.read".to_owned(),
            arguments: r#"{"path":"README.md"}"#.to_owned(),
            resources: vec!["workspace:search-render-workspace:README.md:read".to_owned()],
            egress_destinations: Vec::new(),
            effects: vec![ToolEffectView {
                effect_id: EffectId::new("effect").unwrap(),
                recovery: crate::EffectRecoveryView::SafeRetry,
            }],
            approval: None,
            state: crate::ToolViewState::Succeeded,
            outcome: result.map(|result| {
                CanonicalToolOutcome::Effect(EffectToolOutcome {
                    effect_id: EffectId::new("effect").unwrap(),
                    outcome: EffectOutcome::Applied,
                    result: Some(result),
                })
            }),
        }
    }
}
