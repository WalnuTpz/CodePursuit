use crate::model_settings::SettingChoice;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// The small shared picker used by settings and requests whose values are already known
/// locally.  Model discovery deliberately keeps its separate filterable
/// picker because its catalog is supplied by the Provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OptionPickerKind {
    Effort,
    Thinking,
    Language,
    ForkRequest,
    ToolImage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OptionPicker {
    kind: OptionPickerKind,
    title: &'static str,
    description: String,
    options: Vec<SettingChoice>,
    current: String,
    selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OptionPickerSnapshot {
    pub(super) title: &'static str,
    pub(super) description: String,
    pub(super) options: Vec<SettingChoice>,
    pub(super) current: String,
    pub(super) selected: usize,
}

pub(super) enum OptionPickerKeyAction {
    Continue,
    Cancel,
    Select(String),
}

impl OptionPicker {
    pub(super) fn new(
        kind: OptionPickerKind,
        title: &'static str,
        description: impl Into<String>,
        options: Vec<SettingChoice>,
        current: String,
    ) -> Self {
        assert!(
            !options.is_empty(),
            "an option picker needs a real choice list"
        );
        let selected = options
            .iter()
            .position(|option| option.value == current)
            .unwrap_or(0);
        Self {
            kind,
            title,
            description: description.into(),
            options,
            current,
            selected,
        }
    }

    pub(super) fn kind(&self) -> OptionPickerKind {
        self.kind
    }

    pub(super) fn snapshot(&self) -> OptionPickerSnapshot {
        OptionPickerSnapshot {
            title: self.title,
            description: self.description.clone(),
            options: self.options.clone(),
            current: self.current.clone(),
            selected: self.selected,
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> OptionPickerKeyAction {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return OptionPickerKeyAction::Cancel;
        }
        match key.code {
            KeyCode::Esc => OptionPickerKeyAction::Cancel,
            KeyCode::Enter => {
                OptionPickerKeyAction::Select(self.options[self.selected].value.clone())
            }
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                OptionPickerKeyAction::Continue
            }
            KeyCode::Down => {
                self.selected = self.selected.saturating_add(1).min(self.options.len() - 1);
                OptionPickerKeyAction::Continue
            }
            KeyCode::PageUp => {
                self.selected = self.selected.saturating_sub(6);
                OptionPickerKeyAction::Continue
            }
            KeyCode::PageDown => {
                self.selected = self.selected.saturating_add(6).min(self.options.len() - 1);
                OptionPickerKeyAction::Continue
            }
            KeyCode::Home => {
                self.selected = 0;
                OptionPickerKeyAction::Continue
            }
            KeyCode::End => {
                self.selected = self.options.len().saturating_sub(1);
                OptionPickerKeyAction::Continue
            }
            _ => OptionPickerKeyAction::Continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyEvent;

    fn options() -> Vec<SettingChoice> {
        vec![
            SettingChoice {
                value: "default".to_owned(),
                label: "default (native)".to_owned(),
            },
            SettingChoice {
                value: "low".to_owned(),
                label: "low".to_owned(),
            },
        ]
    }

    #[test]
    fn current_option_is_selected_and_cancel_does_not_change_it() {
        let mut picker = OptionPicker::new(
            OptionPickerKind::Effort,
            "Reasoning effort",
            "Native levels for this model",
            options(),
            "low".to_owned(),
        );
        assert_eq!(picker.snapshot().selected, 1);
        assert!(matches!(
            picker.key(KeyEvent::from(KeyCode::Esc)),
            OptionPickerKeyAction::Cancel
        ));
        assert_eq!(picker.snapshot().current, "low");
    }

    #[test]
    fn arrows_and_enter_return_the_selected_value() {
        let mut picker = OptionPicker::new(
            OptionPickerKind::Language,
            "Reply language",
            "Agent reply prose, not the TUI locale",
            options(),
            "default".to_owned(),
        );
        picker.key(KeyEvent::from(KeyCode::Down));
        assert!(matches!(
            picker.key(KeyEvent::from(KeyCode::Enter)),
            OptionPickerKeyAction::Select(value) if value == "low"
        ));
    }
}
