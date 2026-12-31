use crate::terminal_text::terminal_text;
use codepursuit_providers::AvailableModel;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;

/// The small amount of state needed while browsing the Provider's actual model
/// catalog.  The catalog is deliberately kept as returned by the Provider so
/// that an empty or failed discovery cannot silently turn into a guessed list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ModelPicker {
    models: Vec<AvailableModel>,
    current_model: String,
    anthropic_messages: bool,
    query: String,
    selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ModelPickerSnapshot {
    pub(super) models: Vec<AvailableModel>,
    pub(super) current_model: String,
    pub(super) anthropic_messages: bool,
    pub(super) query: String,
    pub(super) selected: usize,
}

pub(super) enum ModelPickerKeyAction {
    Continue,
    Cancel,
    Select(AvailableModel),
}

impl ModelPicker {
    pub(super) fn new(
        models: Vec<AvailableModel>,
        current_model: &str,
        anthropic_messages: bool,
    ) -> Self {
        let selected = models
            .iter()
            .position(|model| model.id == current_model)
            .unwrap_or(0);
        Self {
            models,
            current_model: current_model.to_owned(),
            anthropic_messages,
            query: String::new(),
            selected,
        }
    }

    pub(super) fn snapshot(&self) -> ModelPickerSnapshot {
        let matches = self.matches();
        ModelPickerSnapshot {
            models: matches
                .iter()
                .map(|index| self.models[*index].clone())
                .collect(),
            current_model: self.current_model.clone(),
            anthropic_messages: self.anthropic_messages,
            query: self.query.clone(),
            selected: self.selected,
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> ModelPickerKeyAction {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return ModelPickerKeyAction::Cancel;
        }
        match key.code {
            KeyCode::Esc => ModelPickerKeyAction::Cancel,
            KeyCode::Enter => {
                let model = self
                    .matches()
                    .get(self.selected)
                    .and_then(|index| self.models.get(*index))
                    .cloned();
                match model {
                    Some(model) => ModelPickerKeyAction::Select(model),
                    None => ModelPickerKeyAction::Continue,
                }
            }
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                ModelPickerKeyAction::Continue
            }
            KeyCode::Down => {
                let count = self.matches().len();
                if count > 0 {
                    self.selected = self.selected.saturating_add(1).min(count - 1);
                }
                ModelPickerKeyAction::Continue
            }
            KeyCode::PageUp => {
                self.selected = self.selected.saturating_sub(6);
                ModelPickerKeyAction::Continue
            }
            KeyCode::PageDown => {
                let count = self.matches().len();
                if count > 0 {
                    self.selected = self.selected.saturating_add(6).min(count - 1);
                }
                ModelPickerKeyAction::Continue
            }
            KeyCode::Home => {
                self.selected = 0;
                ModelPickerKeyAction::Continue
            }
            KeyCode::End => {
                self.selected = self.matches().len().saturating_sub(1);
                ModelPickerKeyAction::Continue
            }
            KeyCode::Backspace => {
                let boundary = self
                    .query
                    .grapheme_indices(true)
                    .next_back()
                    .map_or(0, |(index, _)| index);
                self.query.truncate(boundary);
                self.selected = 0;
                ModelPickerKeyAction::Continue
            }
            KeyCode::Char(character)
                if !key.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) =>
            {
                if !character.is_control() {
                    self.query.push(character);
                    self.selected = 0;
                }
                ModelPickerKeyAction::Continue
            }
            _ => ModelPickerKeyAction::Continue,
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        self.query
            .extend(text.chars().filter(|character| !character.is_control()));
        self.selected = 0;
    }

    fn matches(&self) -> Vec<usize> {
        let query = self.query.to_lowercase();
        self.models
            .iter()
            .enumerate()
            .filter(|(_, model)| {
                query.is_empty()
                    || model.id.to_lowercase().contains(&query)
                    || model
                        .name
                        .as_deref()
                        .is_some_and(|name| name.to_lowercase().contains(&query))
            })
            .map(|(index, _)| index)
            .collect()
    }
}

/// Render one-line labels even when a Provider returns control characters or
/// line breaks in a model id/display name. `terminal_text` neutralizes escape
/// controls; flattening line breaks keeps the catalog layout bounded.
pub(super) fn safe_model_text(text: &str) -> String {
    terminal_text(text)
        .replace('\n', "\\n")
        .replace('\t', "\\t")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyEvent;

    fn model(id: &str, name: Option<&str>) -> AvailableModel {
        AvailableModel {
            id: id.to_owned(),
            name: name.map(str::to_owned),
            context_tokens: None,
            input_tokens: None,
            output_tokens: None,
            effort_tokens: Vec::new(),
            anthropic_thinking_adaptive: None,
            anthropic_thinking_enabled: None,
            anthropic_image_input_supported: None,
        }
    }

    #[test]
    fn filter_and_keyboard_selection_use_only_the_returned_catalog() {
        let mut picker = ModelPicker::new(
            vec![
                model("deepseek-v4-flash", Some("Flash")),
                model("deepseek-v4-pro", Some("Pro")),
            ],
            "deepseek-v4-flash",
            false,
        );
        picker.paste("pro");
        assert_eq!(picker.snapshot().models[0].id, "deepseek-v4-pro");
        assert!(matches!(
            picker.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ModelPickerKeyAction::Select(model) if model.id == "deepseek-v4-pro"
        ));
    }

    #[test]
    fn cancel_and_empty_filter_do_not_touch_the_catalog() {
        let mut picker = ModelPicker::new(vec![model("one", None)], "one", false);
        assert!(matches!(
            picker.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            ModelPickerKeyAction::Cancel
        ));
        assert_eq!(picker.snapshot().models.len(), 1);
        picker.paste("missing");
        assert!(matches!(
            picker.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            ModelPickerKeyAction::Continue
        ));
    }

    #[test]
    fn model_text_neutralizes_terminal_controls_and_line_breaks() {
        let text = safe_model_text("name\u{001b}[31m\nnext\tpart");
        assert_eq!(text, "name\\u{001B}[31m\\nnext\\tpart");
    }
}
