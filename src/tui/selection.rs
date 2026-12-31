use ratatui::Frame;
use ratatui::buffer::{Buffer, Cell};
use ratatui::crossterm::clipboard::CopyToClipboard;
use ratatui::crossterm::execute;
use ratatui::layout::Rect;
use std::cmp::Ordering;
use std::io;
use std::sync::Arc;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::style;

pub(super) const MAX_COPY_BYTES: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Point {
    row: usize,
    column: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Range {
    start: Point,
    end: Point,
}

impl Range {
    fn ordered(self) -> Self {
        match self.start.row.cmp(&self.end.row) {
            Ordering::Less => self,
            Ordering::Greater => Self {
                start: self.end,
                end: self.start,
            },
            Ordering::Equal if self.start.column <= self.end.column => self,
            Ordering::Equal => Self {
                start: self.end,
                end: self.start,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CellText {
    cell: Cell,
    continuation: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SurfaceRow {
    cells: Vec<CellText>,
}

/// The final transcript cells from one rendered viewport.
///
/// This is intentionally bounded by the terminal viewport. It is shared with
/// the owner only while a mouse gesture is in progress, so selection text does
/// not change underneath the user's drag when live output advances.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TranscriptSurface {
    area: Rect,
    terminal_area: Rect,
    rows: Vec<SurfaceRow>,
    pub(super) links: Vec<crate::source_link::ScreenLink>,
}

impl TranscriptSurface {
    pub(super) fn capture(frame: &mut Frame<'_>, area: Rect) -> Self {
        let buffer = frame.buffer_mut();
        Self::capture_buffer(buffer, area)
    }

    fn capture_buffer(buffer: &Buffer, area: Rect) -> Self {
        let mut rows = Vec::with_capacity(area.height as usize);
        for row in 0..area.height {
            let mut cells = Vec::with_capacity(area.width as usize);
            for column in 0..area.width {
                let position = (area.x.saturating_add(column), area.y.saturating_add(row));
                let cell = buffer
                    .cell(position)
                    .expect("transcript surface lies inside the rendered buffer")
                    .clone();
                let continuation = cells
                    .last()
                    .is_some_and(|cell: &CellText| cell_width(cell.cell.symbol()) > 1)
                    && cell.symbol() == " ";
                cells.push(CellText { cell, continuation });
            }
            rows.push(SurfaceRow { cells });
        }
        Self {
            area,
            terminal_area: buffer.area,
            rows,
            links: Vec::new(),
        }
    }

    pub(super) fn link_at(&self, column: u16, row: u16) -> Option<&str> {
        self.links
            .iter()
            .find(|link| link.area.contains((column, row).into()))
            .map(|link| link.target.as_ref())
    }

    pub(super) fn matches_terminal(&self, area: Rect) -> bool {
        self.terminal_area == area
    }

    pub(super) fn point(&self, column: u16, row: u16) -> Option<Point> {
        if column < self.area.x
            || row < self.area.y
            || column >= self.area.x.saturating_add(self.area.width)
            || row >= self.area.y.saturating_add(self.area.height)
        {
            return None;
        }
        let row = usize::from(row - self.area.y);
        let column = usize::from(column - self.area.x);
        Some(self.normalize_point(Point { row, column }))
    }

    fn normalize_point(&self, mut point: Point) -> Point {
        let row = &self.rows[point.row];
        while point.column > 0 && row.cells[point.column].continuation {
            point.column -= 1;
        }
        point
    }

    fn normalize_range(&self, range: Range) -> Range {
        let range = range.ordered();
        Range {
            start: self.normalize_point(range.start),
            end: self.normalize_point(range.end),
        }
        .ordered()
    }

    fn copy_range(&self, range: Range) -> Option<CopyPayload> {
        let range = self.normalize_range(range);
        let mut text = String::new();
        let mut truncated = false;
        for row in range.start.row..=range.end.row {
            if row > range.start.row && !push_bounded(&mut text, "\n", &mut truncated) {
                break;
            }
            let row_data = &self.rows[row];
            let start = if row == range.start.row {
                range.start.column
            } else {
                0
            };
            let end = if row == range.end.row {
                range.end.column
            } else {
                row_data.cells.len() - 1
            };
            assert!(start <= end, "ordered selection points produce a row range");
            let mut line = String::new();
            for cell in row_data.cells.iter().take(end + 1).skip(start) {
                if !cell.continuation {
                    line.push_str(cell.cell.symbol());
                }
            }
            let line = line.trim_end_matches(' ');
            if !push_bounded(&mut text, line, &mut truncated) {
                break;
            }
            if truncated {
                break;
            }
        }
        if text.is_empty() {
            None
        } else {
            Some(CopyPayload { text, truncated })
        }
    }

    pub(super) fn paint(&self, frame: &mut Frame<'_>, range: Range) {
        let range = self.normalize_range(range);
        let buffer = frame.buffer_mut();
        for row in range.start.row..=range.end.row {
            let row_data = &self.rows[row];
            let start = if row == range.start.row {
                range.start.column
            } else {
                0
            };
            let end = if row == range.end.row {
                range.end.column
            } else {
                row_data.cells.len() - 1
            };
            assert!(start <= end, "ordered selection points produce a row range");
            for column in start..=end {
                let position = (
                    self.area.x.saturating_add(column as u16),
                    self.area.y.saturating_add(row as u16),
                );
                let cell = buffer
                    .cell_mut(position)
                    .expect("transcript surface lies inside the rendered buffer");
                cell.set_style(style::selected());
            }
        }
    }

    pub(super) fn restore(&self, frame: &mut Frame<'_>) {
        let buffer = frame.buffer_mut();
        for (row, row_data) in self.rows.iter().enumerate() {
            for (column, cell) in row_data.cells.iter().enumerate() {
                let position = (
                    self.area.x.saturating_add(column as u16),
                    self.area.y.saturating_add(row as u16),
                );
                *buffer
                    .cell_mut(position)
                    .expect("transcript surface lies inside the rendered buffer") =
                    cell.cell.clone();
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CopyPayload {
    pub(super) text: String,
    pub(super) truncated: bool,
}

#[derive(Clone, Debug)]
pub(super) struct SelectionState {
    surface: Arc<TranscriptSurface>,
    anchor: Point,
    active: Point,
    dragged: bool,
}

impl SelectionState {
    pub(super) fn begin(surface: Arc<TranscriptSurface>, point: Point) -> Self {
        Self {
            surface,
            anchor: point,
            active: point,
            dragged: false,
        }
    }

    pub(super) fn update(&mut self, point: Point) {
        self.active = point;
        self.dragged = true;
    }

    pub(super) fn update_at(&mut self, column: u16, row: u16) -> bool {
        if let Some(point) = self.surface.point(column, row) {
            self.update(point);
            true
        } else {
            false
        }
    }

    pub(super) fn finish_copy(&mut self) -> Option<CopyPayload> {
        if !self.dragged {
            return None;
        }
        self.surface.copy_range(Range {
            start: self.anchor,
            end: self.active,
        })
    }

    pub(super) fn dragged(&self) -> bool {
        self.dragged
    }

    pub(super) fn highlight(&self) -> Range {
        self.surface.normalize_range(Range {
            start: self.anchor,
            end: self.active,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Highlight {
    pub(super) range: Range,
    pub(super) surface: Arc<TranscriptSurface>,
}

impl SelectionState {
    pub(super) fn highlight_state(&self) -> Highlight {
        Highlight {
            range: self.highlight(),
            surface: Arc::clone(&self.surface),
        }
    }
}

pub(super) fn bounded_copy(text: &str) -> Option<CopyPayload> {
    if text.is_empty() {
        return None;
    }
    if text.len() <= MAX_COPY_BYTES {
        return Some(CopyPayload {
            text: text.to_owned(),
            truncated: false,
        });
    }
    let end = grapheme_end(text, MAX_COPY_BYTES);
    Some(CopyPayload {
        text: text[..end].to_owned(),
        truncated: true,
    })
}

pub(super) fn request_clipboard(text: &str) -> io::Result<()> {
    execute!(
        io::stdout(),
        CopyToClipboard::to_clipboard_from(text.as_bytes())
    )
}

fn push_bounded(output: &mut String, value: &str, truncated: &mut bool) -> bool {
    if *truncated {
        return false;
    }
    let available = MAX_COPY_BYTES.saturating_sub(output.len());
    if value.len() <= available {
        output.push_str(value);
        return true;
    }
    let end = grapheme_end(value, available);
    output.push_str(&value[..end]);
    *truncated = true;
    false
}

fn cell_width(symbol: &str) -> usize {
    UnicodeWidthStr::width(symbol)
}

fn grapheme_end(text: &str, limit: usize) -> usize {
    text.grapheme_indices(true)
        .map(|(index, _)| index)
        .take_while(|index| *index <= limit)
        .last()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{render, tests::adapter};
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn renderer_resize_can_arrive_before_owner_clears_selection() {
        let mut adapter = adapter(&["line one\nline two"]);
        let mut renderer =
            render::Renderer::with_interactions(Arc::clone(&adapter.mailbox.interactions));
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        adapter.draw().unwrap();
        let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let surface = adapter.current_selection_surface().unwrap();
        let point = surface.point(2, 3).unwrap();
        adapter.selection = Some(SelectionState::begin(surface, point));
        adapter.draw().unwrap();
        let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        terminal.backend_mut().resize(20, 8);
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
    }

    fn surface(lines: &[&str]) -> Arc<TranscriptSurface> {
        let area = Rect::new(10, 4, 20, lines.len() as u16);
        let mut buffer = Buffer::empty(area);
        for (row, line) in lines.iter().enumerate() {
            buffer.set_string(
                area.x,
                area.y + row as u16,
                line,
                ratatui::style::Style::default(),
            );
        }
        Arc::new(TranscriptSurface::capture_buffer(&buffer, area))
    }

    #[test]
    fn selection_reverses_default_colors_on_highlighted_transcript_text() {
        let mut terminal = Terminal::new(TestBackend::new(4, 1)).unwrap();
        let area = Rect::new(0, 0, 4, 1);
        terminal
            .draw(|frame| {
                frame.buffer_mut().set_string(
                    0,
                    0,
                    "xy",
                    Style::default()
                        .fg(Color::Indexed(4))
                        .bg(Color::Rgb(20, 40, 60))
                        .add_modifier(Modifier::BOLD | Modifier::DIM),
                );
                let surface = TranscriptSurface::capture(frame, area);
                surface.paint(
                    frame,
                    Range {
                        start: Point { row: 0, column: 0 },
                        end: Point { row: 0, column: 0 },
                    },
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let selected = &buffer[(0, 0)];
        assert_eq!(selected.symbol(), "x");
        assert_eq!((selected.fg, selected.bg), (Color::Reset, Color::Reset));
        assert!(
            selected
                .modifier
                .contains(Modifier::REVERSED | Modifier::BOLD)
        );
        assert!(!selected.modifier.contains(Modifier::DIM));
        let unselected = &buffer[(1, 0)];
        assert_eq!(unselected.fg, Color::Indexed(4));
        assert!(unselected.modifier.contains(Modifier::DIM));
        assert!(!unselected.modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn dragging_a_focused_activity_highlights_only_the_copied_text() {
        let mut adapter = adapter(&["placeholder"]);
        Arc::make_mut(&mut adapter.view).items[0].content =
            crate::ProductViewContent::ContextSummary {
                context_epoch: codepursuit_protocol::ContextEpoch(1),
                covered_ledger_entries: 1,
                text: "saved context".to_owned(),
                usage: Vec::new(),
                elapsed_millis: None,
                diagnostics: Vec::new(),
            };
        let mut renderer =
            render::Renderer::with_interactions(Arc::clone(&adapter.mailbox.interactions));
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        adapter.draw().unwrap();
        let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let hit = adapter.mailbox.interactions.lock().unwrap().expandables[0];

        // F6 uses the same focus movement, then publishes a freshly rendered surface.
        adapter.move_expandable_focus(1);
        assert_eq!(adapter.expandable_focus, Some(hit.id));
        adapter.draw().unwrap();
        let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert!((hit.area.x..hit.area.right()).all(|column| {
            buffer[(column, hit.area.y)]
                .modifier
                .contains(Modifier::REVERSED)
        }));
        let start = (hit.area.x..hit.area.right() - 2)
            .find(|column| {
                buffer[(*column, hit.area.y)].symbol() == "C"
                    && buffer[(*column + 1, hit.area.y)].symbol() == "o"
                    && buffer[(*column + 2, hit.area.y)].symbol() == "n"
            })
            .expect("the focused context title is visible");

        // Mouse down retains this surface before clearing focus; dragging freezes it.
        let surface = adapter.current_selection_surface().unwrap();
        let mut selection = SelectionState::begin(
            Arc::clone(&surface),
            surface.point(start, hit.area.y).unwrap(),
        );
        assert!(selection.update_at(start + 2, hit.area.y));
        adapter.expandable_focus = None;
        adapter.selection = Some(selection);
        adapter.draw().unwrap();
        let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let mut highlighted = String::new();
        for column in hit.area.x..hit.area.right() {
            let cell = &buffer[(column, hit.area.y)];
            let reversed = cell.modifier.contains(Modifier::REVERSED);
            assert_eq!(reversed, (start..=start + 2).contains(&column));
            if reversed {
                highlighted.push_str(cell.symbol());
            }
        }
        let copied = adapter.selection.as_mut().unwrap().finish_copy().unwrap();
        assert_eq!(highlighted, "Con");
        assert_eq!(highlighted, copied.text);
    }

    #[test]
    fn reverse_selection_across_wrapped_rows_preserves_graphemes() {
        let surface = surface(&["a界b", "下一行"]);
        let mut selection = SelectionState::begin(
            Arc::clone(&surface),
            surface.point(14, 5).expect("end point in surface"),
        );
        selection.update(surface.point(10, 4).expect("start point in surface"));
        assert_eq!(selection.finish_copy().unwrap().text, "a界b\n下一行");
    }

    #[test]
    fn clicking_the_second_cell_of_a_wide_grapheme_selects_the_grapheme() {
        let surface = surface(&["a界b"]);
        let mut selection = SelectionState::begin(
            Arc::clone(&surface),
            surface.point(12, 4).expect("wide grapheme cell"),
        );
        selection.update(surface.point(12, 4).expect("wide grapheme cell"));
        assert_eq!(selection.finish_copy().unwrap().text, "界");
    }

    #[test]
    fn large_copy_is_bounded_at_a_grapheme_boundary() {
        let payload = bounded_copy(&"界".repeat(MAX_COPY_BYTES)).unwrap();
        assert!(payload.truncated);
        assert!(payload.text.len() <= MAX_COPY_BYTES);
        assert!(std::str::from_utf8(payload.text.as_bytes()).is_ok());
        let text = "a".repeat(MAX_COPY_BYTES - 1) + "👩‍💻";
        let payload = bounded_copy(&text).unwrap();
        assert_eq!(payload.text.len(), MAX_COPY_BYTES - 1);
    }

    #[test]
    fn a_click_without_drag_does_not_replace_the_clipboard() {
        let surface = surface(&["clickable text"]);
        let point = surface.point(10, 4).unwrap();
        let mut selection = SelectionState::begin(surface, point);
        assert!(selection.finish_copy().is_none());
    }
}
