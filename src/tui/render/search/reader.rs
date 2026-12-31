use super::{SearchHit, SearchRenderer, selection_index};
use crate::input::ui_text;
use crate::terminal_text::terminal_text;
use crate::tui::selection::{self, CopyPayload};
use crate::tui::{ConversationSearch, next_boundary, previous_boundary, render, style};
use ratatui::Frame;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use std::ops::Range;
use std::sync::Arc;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

// Share only the public search projection. Reading a hit freezes those messages
// while the normal transcript continues to receive updates.
pub(super) struct Message {
    pub(super) label: String,
    pub(super) lines: Arc<[String]>,
}

#[derive(Clone)]
pub(in crate::tui) struct Target {
    messages: Arc<[Message]>,
    hits: Arc<[SearchHit]>,
    query: String,
}

impl SearchRenderer {
    pub(in crate::tui) fn target(&self) -> Option<Target> {
        (!self.hits.is_empty()).then(|| Target {
            messages: self.messages.clone(),
            hits: self.hits.clone(),
            query: self.query.clone(),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Point {
    item: usize,
    line: usize,
    byte: usize,
}

#[derive(Clone)]
pub(in crate::tui) struct Reader {
    source: Target,
    index: usize,
    cursor: Point,
    anchor: Option<Point>,
    drag: Option<Point>,
    rows: Arc<[Point]>,
    top: usize,
    body: Rect,
    pub(in crate::tui) notice: Option<String>,
}

fn body_area(terminal: Rect) -> Rect {
    let area = render::conversation_area(terminal);
    Rect::new(
        area.x + 3,
        area.y + 3,
        area.width.saturating_sub(5),
        area.height.saturating_sub(5),
    )
}

fn symbol(text: &str) -> &str {
    if text == "\t" { "→ " } else { text }
}

impl Target {
    pub(in crate::tui) fn open(self, search: &ConversationSearch, area: Rect) -> Option<Reader> {
        if search.query != self.query {
            return None;
        }
        let index = selection_index(search.selection, self.hits.len());
        let mut reader = Reader {
            cursor: self.position(index),
            index,
            source: self,
            anchor: None,
            drag: None,
            rows: Arc::default(),
            body: Rect::default(),
            top: 0,
            notice: None,
        };
        reader.resize(area);
        Some(reader)
    }

    fn position(&self, index: usize) -> Point {
        let hit = self.hits[index];
        let text = &self.messages[hit.document].lines[hit.line];
        let byte = text
            .grapheme_indices(true)
            .take_while(|(i, _)| *i <= hit.start)
            .last()
            .map_or(0, |(i, _)| i);
        Point {
            item: hit.document,
            line: hit.line,
            byte,
        }
    }
}

impl Reader {
    pub(in crate::tui) fn hit_index(&self) -> isize {
        self.index as isize
    }

    fn line(&self, point: Point) -> &str {
        &self.source.messages[point.item].lines[point.line]
    }

    fn row(&self, point: Point) -> usize {
        self.rows.partition_point(|p| *p <= point) - 1
    }

    fn end(&self, row: usize) -> usize {
        let start = self.rows[row];
        self.rows
            .get(row + 1)
            .filter(|p| p.byte > 0)
            .map_or_else(|| self.line(start).len(), |p| p.byte)
    }

    fn page(&self) -> usize {
        usize::from(self.body.height).max(1)
    }

    fn center(&mut self) {
        self.top = self
            .row(self.cursor)
            .saturating_sub(self.page() / 3)
            .min(self.rows.len().saturating_sub(self.page()));
    }

    pub(in crate::tui) fn resize(&mut self, area: Rect) {
        let body = body_area(area);
        if self.rows.is_empty() || body.width != self.body.width {
            let width = usize::from(body.width.max(1));
            let mut rows = Vec::new();
            for (item, message) in self.source.messages.iter().enumerate() {
                for (line, text) in message.lines.iter().enumerate() {
                    rows.push(Point {
                        item,
                        line,
                        byte: 0,
                    });
                    if text.len() <= width && !text.contains('\t') {
                        continue;
                    }
                    let mut used = 0;
                    for (byte, grapheme) in text.grapheme_indices(true) {
                        let size = symbol(grapheme).width();
                        if used > 0 && used + size > width {
                            rows.push(Point { item, line, byte });
                            used = 0;
                        }
                        used += size;
                    }
                }
            }
            self.rows = rows.into();
        }
        self.body = body;
        self.center();
    }

    fn at(&self, row: usize, column: usize) -> Point {
        let start = self.rows[row];
        let end = self.end(row);
        let mut x = 0;
        for (offset, grapheme) in self.line(start)[start.byte..end].grapheme_indices(true) {
            x += symbol(grapheme).width();
            if x > column {
                return Point {
                    byte: start.byte + offset,
                    ..start
                };
            }
        }
        Point { byte: end, ..start }
    }

    fn adjacent(&self, point: Point, forward: bool) -> Point {
        let line = self.line(point);
        if forward && point.byte == line.len() {
            self.rows.get(self.row(point) + 1).copied().unwrap_or(point)
        } else if !forward && point.byte == 0 {
            let previous = self.rows[self.row(point).saturating_sub(1)];
            if point == previous {
                return point;
            }
            Point {
                byte: self.line(previous).len(),
                ..previous
            }
        } else {
            let byte = if forward {
                next_boundary(line, point.byte)
            } else {
                previous_boundary(line, point.byte)
            };
            Point { byte, ..point }
        }
    }

    fn vertical(&self, delta: isize) -> Point {
        let row = self.row(self.cursor);
        let next = row.saturating_add_signed(delta).min(self.rows.len() - 1);
        let start = self.rows[row];
        let x = self.line(start)[start.byte..self.cursor.byte]
            .graphemes(true)
            .map(|g| symbol(g).width())
            .sum();
        let point = self.at(next, x);
        if self.row(point) != next {
            self.adjacent(point, false)
        } else {
            point
        }
    }

    fn selection(&self) -> Option<Range<Point>> {
        let anchor = self.anchor.filter(|p| *p != self.cursor)?;
        Some(anchor.min(self.cursor)..anchor.max(self.cursor))
    }

    pub(in crate::tui) fn copy(&self) -> Option<CopyPayload> {
        let range = self.selection().unwrap_or_else(|| {
            let item = self.cursor.item;
            let lines = &self.source.messages[item].lines;
            let last = lines.len() - 1;
            Point {
                item,
                line: 0,
                byte: 0,
            }..Point {
                item,
                line: last,
                byte: lines[last].len(),
            }
        });
        // Wraps split a source line at a byte boundary. Only an actual
        // line or message boundary contributes a newline to the selection.
        let mut text = String::new();
        let first = self.row(range.start);
        let last = self.row(range.end);
        for row in first..=last {
            let point = self.rows[row];
            if row > first && point.byte == 0 {
                text.push('\n');
            }
            let start = if row == first {
                range.start.byte
            } else {
                point.byte
            };
            let end = if row == last {
                range.end.byte
            } else {
                self.end(row)
            };
            text.push_str(&self.line(point)[start..end]);
            if text.len() > selection::MAX_COPY_BYTES {
                return selection::bounded_copy(&text);
            }
        }
        (!text.is_empty()).then_some(CopyPayload {
            text,
            truncated: false,
        })
    }

    pub(in crate::tui) fn key(&mut self, key: KeyEvent) {
        let page = self.page().saturating_sub(1).max(1) as isize;
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let old = self.cursor;
        let row = self.row(old);
        let next = match key.code {
            KeyCode::Char('n' | 'N') => {
                let delta = if shift || key.code == KeyCode::Char('N') {
                    -1
                } else {
                    1
                };
                self.index = selection_index(self.index as isize + delta, self.source.hits.len());
                self.cursor = self.source.position(self.index);
                self.anchor = None;
                self.drag = None;
                self.notice = None;
                self.center();
                return;
            }
            KeyCode::Left | KeyCode::Right => self.adjacent(old, key.code == KeyCode::Right),
            KeyCode::Up => self.vertical(-1),
            KeyCode::Down => self.vertical(1),
            KeyCode::PageUp => self.vertical(-page),
            KeyCode::PageDown => self.vertical(page),
            KeyCode::Home => Point { byte: 0, ..old },
            KeyCode::End => Point {
                byte: self.line(old).len(),
                ..old
            },
            _ => return,
        };
        self.notice = None;
        if shift || self.drag.is_some() {
            self.anchor.get_or_insert(old);
        } else {
            self.anchor = None;
        }
        self.cursor = next;
        let new = self.row(next);
        self.top = self
            .top
            .saturating_add_signed(new as isize - row as isize)
            .min(self.rows.len().saturating_sub(self.page()));
    }

    pub(in crate::tui) fn mouse(&mut self, event: MouseEvent) {
        match event.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let delta = if event.kind == MouseEventKind::ScrollUp {
                    -3
                } else {
                    3
                };
                self.notice = None;
                self.top = self
                    .top
                    .saturating_add_signed(delta)
                    .min(self.rows.len().saturating_sub(self.page()));
                if self.anchor.is_none() {
                    let cursor = self.row(self.cursor);
                    let visible = cursor.clamp(self.top, self.top + self.page() - 1);
                    if cursor != visible {
                        self.cursor = self.rows[visible];
                    }
                }
                return;
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.drag = None;
                return;
            }
            MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left) => {}
            _ => return,
        }
        if !self.body.contains((event.column, event.row).into()) {
            return;
        }
        let row = self.top + usize::from(event.row - self.body.y);
        if row >= self.rows.len() {
            return;
        }
        let at = self.at(row, usize::from(event.column - self.body.x));
        self.notice = None;
        if event.kind == MouseEventKind::Down(MouseButton::Left) {
            self.drag = Some(at);
            self.anchor = None;
            self.cursor = at;
        } else if let Some(start) = self.drag {
            let after = |p: Point| Point {
                byte: next_boundary(self.line(p), p.byte),
                ..p
            };
            let (anchor, cursor) = if at >= start {
                (start, after(at))
            } else {
                (after(start), at)
            };
            self.anchor = Some(anchor);
            self.cursor = cursor;
        }
    }

    pub(in crate::tui) fn render(&self, frame: &mut Frame<'_>, area: Rect) {
        if self.body != body_area(frame.area()) {
            let mut resized = self.clone();
            resized.resize(frame.area());
            resized.render(frame, area);
            return;
        }
        let hit = self.source.hits[self.index];
        let title = format!(
            " {} · {}/{} · {} ",
            ui_text("Reading", "回读"),
            self.index + 1,
            self.source.hits.len(),
            terminal_text(&self.source.query)
        );
        let panel = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(style::focus());
        let inner = panel.inner(area);
        frame.render_widget(panel, area);
        if inner.is_empty() {
            return;
        }
        let item = self.cursor.item;
        let message = &self.source.messages[item];
        let header = format!(
            "  {} · {} {}/{} · {} {}/{}",
            terminal_text(&message.label),
            ui_text("item", "条目"),
            item + 1,
            self.source.messages.len(),
            ui_text("line", "行"),
            self.cursor.line + 1,
            message.lines.len()
        );
        frame.render_widget(
            Paragraph::new(header).style(style::emphasis()),
            Rect { height: 1, ..inner },
        );
        let selected = self.selection();
        let cursor_row = self.row(self.cursor);
        let mut lines = Vec::new();
        for (row, &point) in self
            .rows
            .iter()
            .enumerate()
            .skip(self.top)
            .take(self.page())
        {
            let role = if point.line == 0 && point.byte == 0 {
                match self.source.messages[point.item].label.as_str() {
                    "You" => "› ",
                    "CodePursuit" => "◆ ",
                    _ => "· ",
                }
            } else {
                "  "
            };
            let mut spans = vec![Span::styled(role, style::focus())];
            let end = self.end(row);
            let text = &self.line(point)[point.byte..end];
            for (offset, g) in text.grapheme_indices(true) {
                let p = Point {
                    byte: point.byte + offset,
                    ..point
                };
                let style = if selected.as_ref().is_some_and(|range| range.contains(&p)) {
                    style::selected()
                } else if hit.document == p.item
                    && hit.line == p.line
                    && hit.start < p.byte + g.len()
                    && hit.end > p.byte
                {
                    style::warning().add_modifier(Modifier::UNDERLINED)
                } else if self.source.messages[point.item].label == "You" {
                    style::emphasis()
                } else {
                    style::body()
                };
                spans.push(Span::styled(symbol(g), style));
            }
            lines.push(Line::from(spans));
            if row == cursor_row && self.body.height > 0 {
                let x: usize = text[..self.cursor.byte - point.byte]
                    .graphemes(true)
                    .map(|g| symbol(g).width())
                    .sum();
                if x < usize::from(self.body.width) {
                    frame.set_cursor_position((
                        self.body.x + x as u16,
                        self.body.y + (row - self.top) as u16,
                    ));
                }
            }
        }
        frame.render_widget(
            Paragraph::new(lines),
            Rect {
                x: inner.x,
                width: inner.width,
                ..self.body
            },
        );
        if inner.height > 1 {
            let hint = if let Some(notice) = &self.notice {
                terminal_text(notice).into_owned()
            } else if selected.is_some() {
                ui_text(
                    "Ctrl+C copy selection · Esc back",
                    "Ctrl+C 复制所选文字 · Esc 返回",
                )
                .into()
            } else if inner.width < 66 {
                ui_text(
                    "Shift+↑↓ select · Ctrl+C copy · Esc back",
                    "Shift+↑↓ 选择 · Ctrl+C 复制 · Esc 返回",
                )
                .into()
            } else {
                ui_text(
                    "Shift+move select · Ctrl+C copy · n/N hits · / search · Esc back",
                    "Shift+方向键选择 · Ctrl+C 复制 · n/N 切换 · / 搜索 · Esc 返回",
                )
                .into()
            };
            frame.render_widget(
                Paragraph::new(hint).style(style::emphasis()),
                Rect {
                    y: inner.bottom() - 1,
                    height: 1,
                    ..inner
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::tests::adapter;

    fn open(messages: &[&str], query: &str, selection: isize) -> Reader {
        let tui = adapter(messages);
        let mut renderer = SearchRenderer::default();
        renderer.sync(&tui.view, query);
        let search = ConversationSearch {
            query: query.into(),
            selection,
            ..Default::default()
        };
        renderer
            .target()
            .unwrap()
            .open(&search, Rect::new(0, 0, 32, 11))
            .unwrap()
    }

    #[test]
    fn third_match_reaches_adjacent_messages_and_wraps_between_hits() {
        let mut reader = open(
            &["fault", "fault", "why?", "fault here", "fixed"],
            "FAULT",
            2,
        );
        assert_eq!(reader.copy().unwrap().text, "fault here");
        reader.key(KeyCode::Up.into());
        assert_eq!(reader.copy().unwrap().text, "why?");
        reader.key(KeyCode::Down.into());
        reader.key(KeyCode::Down.into());
        assert_eq!(reader.copy().unwrap().text, "fixed");
        reader.key(KeyCode::Char('n').into());
        assert_eq!(reader.cursor.item, 0);
        reader.key(KeyCode::Char('N').into());
        assert_eq!(reader.cursor.item, 3);
    }

    #[test]
    fn shift_page_and_reflow_preserve_markdown_indentation_and_graphemes() {
        let text = format!(
            "job\n{}\n\n| 总计 | 42 |\n[源码](src/lib.rs#L1)",
            "\tlet x = '界';  \n".repeat(16)
        );
        let mut reader = open(&[&text], "job", 0);
        let select = |key| KeyEvent::new(key, KeyModifiers::SHIFT);
        reader.key(select(KeyCode::PageDown));
        assert_eq!(
            reader.copy().unwrap().text,
            "job\n".to_owned() + &"\tlet x = '界';  \n".repeat(4)
        );
        reader.resize(Rect::new(0, 0, 15, 10));
        for _ in 0..16 {
            reader.key(select(KeyCode::PageDown));
        }
        reader.key(select(KeyCode::End));
        let copy = reader.copy().unwrap();
        assert_eq!(copy.text, text);
        assert!(!copy.truncated);
        reader.resize(Rect::new(0, 0, 95, 20));
        assert_eq!(reader.copy(), Some(copy));
    }

    #[test]
    fn reverse_drag_includes_both_endpoints_and_retains_the_selected_bytes() {
        let mut reader = open(&["a界e\u{301}z"], "e", 0);
        let mouse = |kind, column| MouseEvent {
            kind,
            column,
            row: 3,
            modifiers: KeyModifiers::NONE,
        };
        reader.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6));
        reader.mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 5));
        reader.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 5));
        assert_eq!(reader.copy().unwrap().text, "界e\u{301}");
    }

    #[test]
    fn copy_write_failure_leaves_the_range_available_for_retry() {
        let mut tui = adapter(&["before token after"]);
        let mut reader = open(&["before token after"], "token", 0);
        for _ in 0..5 {
            reader.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        }
        tui.search = Some(ConversationSearch {
            reader: Some(reader),
            ..Default::default()
        });
        tui.copy_result(false, Err(std::io::Error::other("test writer closed")));
        let reader = tui.search.as_ref().unwrap().reader.as_ref().unwrap();
        assert_eq!(
            reader.notice.as_deref(),
            Some("Copy request failed: test writer closed")
        );
        assert_eq!(reader.copy().unwrap().text, "token");
    }
}
