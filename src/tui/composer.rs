use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Hard-wrapped input rows shared by drawing and vertical cursor movement.
pub(super) struct InputRows<'a> {
    input: &'a str,
    rows: Vec<Range<usize>>,
}

impl<'a> InputRows<'a> {
    pub(super) fn new(input: &'a str, width: u16) -> Self {
        let width = usize::from(width.max(1));
        let mut rows = Vec::new();
        let mut start = 0;
        let mut column = 0;
        for (offset, grapheme) in input.grapheme_indices(true) {
            if grapheme == "\n" {
                rows.push(start..offset);
                start = offset + 1;
                column = 0;
                continue;
            }
            let size = grapheme.width();
            if column > 0 && column + size > width {
                rows.push(start..offset);
                start = offset;
                column = 0;
            }
            column += size;
        }
        rows.push(start..input.len());
        // The insertion point at an exact-width line end occupies the next row.
        if column >= width {
            rows.push(input.len()..input.len());
        }
        Self { input, rows }
    }

    pub(super) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn lines(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.rows.iter().map(|range| &self.input[range.clone()])
    }

    pub(super) fn ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.rows.iter().cloned()
    }

    pub(super) fn cursor(&self, cursor: usize) -> (usize, usize) {
        let row = self.rows.partition_point(|range| range.start <= cursor) - 1;
        (row, self.input[self.rows[row].start..cursor].width())
    }

    pub(super) fn move_vertical(&self, cursor: usize, direction: isize) -> usize {
        let (row, column) = self.cursor(cursor);
        let next = row
            .saturating_add_signed(direction)
            .min(self.rows.len() - 1);
        if next == row {
            return cursor;
        }
        self.position(next, column)
    }

    pub(super) fn position(&self, row: usize, column: usize) -> usize {
        let row = row.min(self.rows.len() - 1);
        let range = &self.rows[row];
        let mut width = 0;
        for (offset, grapheme) in self.input[range.clone()].grapheme_indices(true) {
            let size = grapheme.width();
            if width + size > column {
                return range.start + offset;
            }
            width += size;
        }
        // A soft wrap boundary belongs to the following visual row.
        if self
            .rows
            .get(row + 1)
            .is_some_and(|following| following.start == range.end)
            && range.start < range.end
        {
            return range.start
                + self.input[range.clone()]
                    .grapheme_indices(true)
                    .next_back()
                    .unwrap()
                    .0;
        }
        range.end
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{render, tests::adapter};
    use crate::{
        BuiltinToolPolicy, ProductConfig, SessionApproval, SessionRuntime,
        WorkspaceInstructionPolicy,
    };
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::{Terminal, backend::TestBackend};
    use std::fs;
    use std::sync::Arc;

    #[test]
    fn clicking_the_rendered_composer_edits_the_visible_row_not_the_old_cursor() {
        let mut adapter = adapter(&[]);
        let mut renderer =
            render::Renderer::with_interactions(Arc::clone(&adapter.mailbox.interactions));
        let mut terminal = Terminal::new(TestBackend::new(24, 15)).unwrap();
        let prefix = "earlier line\n".repeat(12);
        adapter.insert_paste(&format!("{prefix}abc界👩‍💻last"));
        adapter.attachments.push(
            codepursuit_core::InputAttachmentPath::new("notes.txt")
                .unwrap()
                .into(),
        );
        adapter.draw().unwrap();
        let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        // The final buffer, not a separately calculated layout, identifies the row.
        let buffer = terminal.backend().buffer();
        let position = buffer
            .content
            .iter()
            .position(|cell| cell.symbol() == "界")
            .unwrap();
        let (column, row) = buffer.pos_of(position);
        let config =
            ProductConfig::from_json(include_str!("../../examples/config.v2.json")).unwrap();
        let root =
            std::env::temp_dir().join(format!("codepursuit-composer-mouse-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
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
            BuiltinToolPolicy::ReadOnly,
            SessionApproval::Deny,
            WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let click = |column, row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let release = |column, row| MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        adapter.mouse(click(column + 1, row), &runtime).unwrap();
        adapter.mouse(release(column + 1, row), &runtime).unwrap();
        assert_eq!(adapter.input_cursor, prefix.len() + "abc".len());
        adapter.insert("X");
        assert_eq!(adapter.input.as_str(), format!("{prefix}abcX界👩‍💻last"));
        // A queued click must not apply offsets from an older draft after typing.
        adapter.mouse(click(column, row), &runtime).unwrap();
        assert_eq!(adapter.input_cursor, prefix.len() + "abcX".len());
        adapter.help = Some(0);
        adapter.draw().unwrap();
        let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        adapter.mouse(click(column, row), &runtime).unwrap();
        assert_eq!(adapter.input.as_str(), format!("{prefix}abcX界👩‍💻last"));
        drop(runtime);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn click_positions_follow_graphemes_and_keep_soft_wrap_ownership() {
        let rows = InputRows::new("a界👩‍💻b\nend", 5);
        assert_eq!(rows.position(0, 0), 0);
        assert_eq!(rows.position(0, 2), 1);
        assert_eq!(rows.position(0, 4), "a界".len());
        assert_eq!(rows.position(0, 80), "a界".len());
        assert_eq!(rows.position(1, 20), "a界👩‍💻b".len());
        assert_eq!(rows.position(2, 1), "a界👩‍💻b\ne".len());
    }

    #[test]
    fn wraps_whitespace_wide_text_and_emoji_on_the_same_rows_as_the_cursor() {
        let input = "one two 三👩‍💻四";
        let rows = InputRows::new(input, 8);
        assert_eq!(rows.lines().collect::<Vec<_>>(), ["one two ", "三👩‍💻四"]);
        assert_eq!(rows.cursor("one two 三".len()), (1, 2));
        assert_eq!(rows.move_vertical("one two 三".len(), -1), 2);
        assert_eq!(rows.move_vertical(2, 1), "one two 三".len());
    }

    #[test]
    fn exact_width_and_empty_lines_keep_a_visible_insertion_point() {
        let rows = InputRows::new("1234", 4);
        assert_eq!(rows.lines().collect::<Vec<_>>(), ["1234", ""]);
        assert_eq!(rows.cursor(4), (1, 0));
        let rows = InputRows::new("1234\n\n猫", 4);
        assert_eq!(rows.lines().collect::<Vec<_>>(), ["1234", "", "猫"]);
        assert_eq!(rows.move_vertical(6, -1), 5);
    }
}
