use super::{
    ApprovalNoteDraft, ComposerSelection, KeyCode, KeyEvent, KeyModifiers, TuiAdapter,
    current_line_end, current_line_start, next_boundary, previous_boundary,
};
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Undo<T> {
    steps: VecDeque<T>,
    typing: Option<(usize, Instant)>,
}

impl<T> Undo<T> {
    // One burst of typing shares its first snapshot. A paste or deletion
    // always gets its own step, even when the next key is already buffered.
    fn record(&mut self, cursor: usize, next: Option<usize>, snapshot: impl FnOnce() -> T) {
        let now = Instant::now();
        let previous = self.typing.take();
        self.typing = next.map(|end| (end, now));
        if next.is_some()
            && previous.is_some_and(|(end, at)| {
                end == cursor && now.duration_since(at) < Duration::from_millis(750)
            })
        {
            return;
        }
        if self.steps.len() == 32 {
            self.steps.pop_front();
        }
        self.steps.push_back(snapshot());
    }

    fn pop(&mut self) -> Option<T> {
        self.typing = None;
        self.steps.pop_back()
    }
}

/// The active span keeps its direction for Shift motion and undo. Marked
/// spans stay put as the user moves to another part of the same input.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Selection {
    pub(super) anchor: usize,
    pub(super) active: usize,
    marked: Vec<Range<usize>>,
}

impl Selection {
    pub(super) fn new(anchor: usize, active: usize) -> Self {
        Self {
            anchor,
            active,
            marked: Vec::new(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.anchor == self.active && self.marked.is_empty()
    }

    pub(super) fn range(&self) -> (usize, usize) {
        (self.anchor.min(self.active), self.anchor.max(self.active))
    }

    pub(super) fn ranges(&self) -> Vec<Range<usize>> {
        let (start, end) = self.range();
        let mut spans = self.marked.clone();
        if start < end {
            let first = spans.partition_point(|span| span.end < start);
            let last = spans.partition_point(|span| span.start <= end);
            let mut combined = start..end;
            if first < last {
                combined.start = start.min(spans[first].start);
                combined.end = end.max(spans[last - 1].end);
            }
            spans.splice(first..last, [combined]);
        }
        spans
    }

    fn pin(&mut self) {
        self.marked = self.ranges();
        self.anchor = self.active;
    }

    fn move_to(&mut self, from: usize, to: usize, extend: bool) {
        if !extend {
            self.anchor = to;
        } else if self.active == self.anchor {
            self.anchor = from;
        }
        self.active = to;
    }
}

// Make one edit from the first selected byte through the last. Keep the gaps
// intact and insert the supplied text once. The existing command, size and
// autosave checks therefore see the entire change, never an intermediate one.
pub(super) fn replacement<'a>(
    input: &str,
    spans: &[Range<usize>],
    fallback: Range<usize>,
    text: &'a str,
) -> (Range<usize>, std::borrow::Cow<'a, str>) {
    let [first, others @ ..] = spans else {
        return (fallback, text.into());
    };
    if others.is_empty() {
        return (first.clone(), text.into());
    }
    let mut content = text.to_owned();
    let mut end = first.end;
    for span in others {
        content.push_str(&input[end..span.start]);
        end = span.end;
    }
    (first.start..end, content.into())
}

#[derive(Default)]
pub(super) struct ComposerEdit {
    input: Arc<String>,
    cursor: usize,
    selection: Option<ComposerSelection>,
    ordinary_slash: bool,
    numbered_answer: bool,
    command_origin: Option<CommandOrigin>,
}

// Editing a recalled selection into a command swaps in the saved draft's
// attachments. Undo must restore both inputs without attaching either one's
// files to the other.
enum CommandOrigin {
    Draft,
    History {
        draft: (Arc<String>, usize),
        item: Option<usize>,
        query: Option<String>,
        attachments: Vec<super::InputAttachmentSelection>,
    },
}

impl TuiAdapter {
    pub(super) fn record_edit(&mut self, next: Option<usize>, entering_command: bool) {
        let numbered_answer = self.is_numbered_answer();
        self.undo.record(self.input_cursor, next, || ComposerEdit {
            input: Arc::clone(&self.input),
            cursor: self.input_cursor,
            selection: self.composer_selection.clone(),
            ordinary_slash: self.ordinary_slash_input,
            numbered_answer,
            command_origin: entering_command.then(|| match &self.history_draft {
                Some(draft) => CommandOrigin::History {
                    draft: draft.clone(),
                    item: self.history_item,
                    query: self.history_query.clone(),
                    attachments: self.attachments.clone(),
                },
                None => CommandOrigin::Draft,
            }),
        });
    }

    fn undo_edit(&mut self) {
        let Some(edit) = self.undo.pop() else {
            return;
        };
        if let Some(origin) = edit.command_origin {
            self.ordinary_hold = None;
            if let CommandOrigin::History {
                draft,
                item,
                query,
                attachments,
            } = origin
            {
                self.history_draft = Some(draft);
                self.history_item = item;
                self.history_query = query;
                self.history_draft_attachments =
                    std::mem::replace(&mut self.attachments, attachments);
            }
        }
        self.input = edit.input;
        self.input_cursor = edit.cursor;
        self.composer_selection = edit.selection;
        self.ordinary_slash_input = edit.ordinary_slash;
        self.numbered_answer = if edit.numbered_answer {
            Arc::downgrade(&self.input)
        } else {
            Default::default()
        };
        self.command_selection = 0;
        self.advance_composer_version();
        if self.pending_interaction().is_none() && self.history_draft.is_none() {
            self.observe_ordinary_change();
        }
        self.follow_composer_cursor();
        self.notice = None;
    }

    pub(super) fn selected_ranges(&self) -> Vec<Range<usize>> {
        self.composer_selection
            .as_ref()
            .filter(|selection| Arc::ptr_eq(&selection.input, &self.input))
            .map_or_else(Vec::new, |selection| selection.spans.ranges())
    }

    pub(super) fn edit_shortcut(&mut self, key: KeyEvent) -> bool {
        let extend = key.modifiers.contains(KeyModifiers::SHIFT);
        let vertical = matches!(key.code, KeyCode::Up | KeyCode::Down)
            && (extend
                || self
                    .composer_selection
                    .as_ref()
                    .is_some_and(|s| !s.spans.marked.is_empty()))
            && (key.modifiers - KeyModifiers::SHIFT).is_empty();
        let action = if vertical {
            let direction = if key.code == KeyCode::Up { -1 } else { 1 };
            Action::Move(
                self.input_rows()
                    .move_vertical(self.input_cursor, direction),
            )
        } else if let Some(action) = shortcut(key, &self.input, self.input_cursor) {
            action
        } else {
            return false;
        };
        match action {
            Action::Undo => self.undo_edit(),
            Action::Mark => {
                self.undo.typing = None;
                if let Some(selection) = &mut self.composer_selection {
                    selection.spans.pin();
                }
            }
            Action::Move(cursor) => {
                self.undo.typing = None;
                let mut selected = self
                    .composer_selection
                    .take()
                    .filter(|s| Arc::ptr_eq(&s.input, &self.input))
                    .map_or_else(Selection::default, |s| s.spans);
                selected.move_to(self.input_cursor, cursor, extend);
                if !selected.is_empty() {
                    self.composer_selection = Some(ComposerSelection {
                        input: Arc::clone(&self.input),
                        spans: selected,
                    });
                }
                if key.code == KeyCode::End && key.modifiers.contains(KeyModifiers::CONTROL) {
                    self.scroll_back = 0;
                }
                self.input_cursor = cursor;
                self.follow_composer_cursor();
            }
            Action::Kill(range) => {
                if !self.delete_composer_selection() && !range.is_empty() {
                    self.history_item = None;
                    self.command_selection = 0;
                    self.kill_buffer = self.input[range.clone()].to_owned();
                    self.replace_composer_range(range.start, range.end, "", false);
                    self.input_cursor = range.start;
                }
                self.follow_composer_cursor();
            }
        }
        true
    }
}

impl ApprovalNoteDraft {
    pub(super) fn edit_key(&mut self, key: KeyEvent, width: u16) {
        let cursor = self.cursor;
        let action = match key.code {
            KeyCode::Up | KeyCode::Down => {
                let rows = super::composer::InputRows::new(&self.text, width);
                let direction = if key.code == KeyCode::Up { -1 } else { 1 };
                Action::Move(rows.move_vertical(cursor, direction))
            }
            KeyCode::Backspace if key.modifiers.is_empty() => {
                Action::Kill(previous_boundary(&self.text, cursor)..cursor)
            }
            KeyCode::Delete if key.modifiers.is_empty() => {
                Action::Kill(cursor..next_boundary(&self.text, cursor))
            }
            _ => {
                let Some(action) = shortcut(key, &self.text, cursor) else {
                    return;
                };
                action
            }
        };
        match action {
            Action::Undo => {
                if let Some((text, cursor, selection)) = self.undo.pop() {
                    self.text = text;
                    self.cursor = cursor;
                    self.selection = selection;
                }
            }
            Action::Mark => {
                self.undo.typing = None;
                self.selection.pin();
            }
            Action::Move(next) => {
                self.undo.typing = None;
                self.selection
                    .move_to(cursor, next, key.modifiers.contains(KeyModifiers::SHIFT));
                self.cursor = next;
            }
            Action::Kill(range) => {
                self.replace(range, "", false);
            }
        }
    }

    pub(super) fn replace(&mut self, fallback: Range<usize>, text: &str, typing: bool) -> bool {
        let (range, content) = replacement(&self.text, &self.selection.ranges(), fallback, text);
        if self.text.len() - range.len() + content.len()
            > codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES
        {
            return false;
        }
        if range.is_empty() && content.is_empty() {
            return true;
        }
        let cursor = range.start + text.len();
        self.undo.record(
            self.cursor,
            (typing && range.is_empty()).then_some(cursor),
            || (self.text.clone(), self.cursor, self.selection.clone()),
        );
        self.text.replace_range(range, &content);
        self.cursor = cursor;
        self.selection = Selection::default();
        true
    }
}

enum Action {
    Mark,
    Move(usize),
    Kill(Range<usize>),
    Undo,
}

fn shortcut(key: KeyEvent, text: &str, cursor: usize) -> Option<Action> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if key.modifiers.contains(KeyModifiers::SUPER) || (ctrl && alt) {
        return None;
    }
    Some(match key.code {
        // Crossterm decodes the traditional Ctrl+_ byte (0x1f) as Ctrl+7.
        KeyCode::Char('7' | '_') if ctrl => Action::Undo,
        KeyCode::Char('-') if ctrl && key.modifiers.contains(KeyModifiers::SHIFT) => Action::Undo,
        KeyCode::Char('m') if alt => Action::Mark,
        KeyCode::Home if ctrl => Action::Move(0),
        KeyCode::End if ctrl => Action::Move(text.len()),
        KeyCode::Home if !alt => Action::Move(current_line_start(text, cursor)),
        KeyCode::End if !alt && !text.is_empty() => Action::Move(current_line_end(text, cursor)),
        KeyCode::Char('a') if ctrl => Action::Move(current_line_start(text, cursor)),
        KeyCode::Char('e') if ctrl => Action::Move(current_line_end(text, cursor)),
        KeyCode::Char('w') if ctrl => Action::Kill(
            previous_token(text, cursor, |g| g.starts_with(char::is_whitespace))..cursor,
        ),
        KeyCode::Char('u') if ctrl => Action::Kill(current_line_start(text, cursor)..cursor),
        KeyCode::Char('k') if ctrl => Action::Kill(cursor..current_line_end(text, cursor)),
        KeyCode::Char('b') if alt => Action::Move(previous_word_boundary(text, cursor)),
        KeyCode::Char('f') if alt => Action::Move(next_word_boundary(text, cursor)),
        KeyCode::Left if alt || ctrl => Action::Move(previous_word_boundary(text, cursor)),
        KeyCode::Right if alt || ctrl => Action::Move(next_word_boundary(text, cursor)),
        KeyCode::Left => Action::Move(previous_boundary(text, cursor)),
        KeyCode::Right => Action::Move(next_boundary(text, cursor)),
        KeyCode::Backspace if ctrl || alt => {
            Action::Kill(previous_word_boundary(text, cursor)..cursor)
        }
        KeyCode::Delete if ctrl || alt => Action::Kill(cursor..next_word_boundary(text, cursor)),
        KeyCode::Char('d') if alt => Action::Kill(cursor..next_word_boundary(text, cursor)),
        _ => return None,
    })
}

// Keep Ctrl+W whitespace-delimited. Word motion also stops at path and
// identifier components. Only split between complete graphemes.
fn previous_token(text: &str, cursor: usize, separator: fn(&str) -> bool) -> usize {
    let mut chars = text[..cursor].grapheme_indices(true).rev().peekable();
    let mut start = cursor;
    while let Some((index, _)) = chars.next_if(|(_, g)| separator(g)) {
        start = index;
    }
    while let Some((index, _)) = chars.next_if(|(_, g)| !separator(g)) {
        start = index;
    }
    start
}

fn separator(grapheme: &str) -> bool {
    grapheme.starts_with(|ch: char| ch.is_whitespace() || ch.is_ascii_punctuation())
}

pub(super) fn previous_word_boundary(text: &str, cursor: usize) -> usize {
    previous_token(text, cursor, separator)
}

pub(super) fn next_word_boundary(text: &str, cursor: usize) -> usize {
    text[cursor..]
        .grapheme_indices(true)
        .skip_while(|(_, g)| !separator(g))
        .find(|(_, g)| !separator(g))
        .map_or(text.len(), |(index, _)| cursor + index)
}
