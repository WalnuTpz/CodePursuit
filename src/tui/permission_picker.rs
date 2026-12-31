use super::{permission_mode_name, style};
use crate::SessionApproval;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PermissionModeOption {
    pub(super) value: &'static str,
    pub(super) title: &'static str,
    pub(super) scope: &'static str,
    pub(super) approval: SessionApproval,
}

pub(super) const OPTIONS: [PermissionModeOption; 3] = [
    PermissionModeOption {
        value: "ask",
        title: "请求批准",
        scope: "Workspace defaults run; other authorized requests ask you",
        approval: SessionApproval::Ask,
    },
    PermissionModeOption {
        value: "auto",
        title: "帮我批准",
        scope: "Workspace defaults run; eligible Host/web requests use bounded review",
        approval: SessionApproval::Auto,
    },
    PermissionModeOption {
        value: "full",
        title: "完全访问权限",
        scope: "Authorized intents run without prompting; default processes use Guarded Host",
        approval: SessionApproval::Full,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PermissionPicker {
    selected: usize,
    current: SessionApproval,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PermissionPickerSnapshot {
    pub(super) selected: usize,
    pub(super) current: SessionApproval,
}

pub(super) enum PermissionPickerKeyAction {
    Continue,
    Cancel,
    Select(SessionApproval),
}

impl PermissionPicker {
    pub(super) fn new(current: SessionApproval) -> Self {
        let selected = OPTIONS
            .iter()
            .position(|option| option.approval == current)
            .unwrap_or(0);
        Self { selected, current }
    }

    pub(super) fn snapshot(&self) -> PermissionPickerSnapshot {
        PermissionPickerSnapshot {
            selected: self.selected,
            current: self.current,
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> PermissionPickerKeyAction {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return PermissionPickerKeyAction::Cancel;
        }
        match key.code {
            KeyCode::Esc => PermissionPickerKeyAction::Cancel,
            KeyCode::Enter => PermissionPickerKeyAction::Select(OPTIONS[self.selected].approval),
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                PermissionPickerKeyAction::Continue
            }
            KeyCode::Down => {
                self.selected = self.selected.saturating_add(1).min(OPTIONS.len() - 1);
                PermissionPickerKeyAction::Continue
            }
            KeyCode::Home => {
                self.selected = 0;
                PermissionPickerKeyAction::Continue
            }
            KeyCode::End => {
                self.selected = OPTIONS.len() - 1;
                PermissionPickerKeyAction::Continue
            }
            _ => PermissionPickerKeyAction::Continue,
        }
    }
}

pub(super) fn can_apply(area: Rect, snapshot: &PermissionPickerSnapshot) -> bool {
    layout(area, snapshot).is_some()
}

pub(super) fn render(frame: &mut Frame<'_>, area: Rect, snapshot: &PermissionPickerSnapshot) {
    if let Some((overlay, picker)) = layout(area, snapshot) {
        frame.render_widget(Clear, overlay);
        frame.render_widget(picker, overlay);
    } else {
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new("Esc cancel · Enlarge terminal\nEnter disabled")
                .wrap(Wrap { trim: true })
                .style(style::warning()),
            area,
        );
    }
}

fn layout(area: Rect, snapshot: &PermissionPickerSnapshot) -> Option<(Rect, Paragraph<'static>)> {
    const APPLY: &str = "Enter apply for this TUI";
    let width = area.width.min(100);
    let block = Block::bordered()
        .title(" Permission mode ")
        .title_bottom(format!(
            " Current: {} ",
            permission_mode_name(snapshot.current)
        ))
        .border_style(style::warning());
    let inner = block.inner(Rect::new(area.x, area.y, width, area.height));
    if usize::from(inner.width) < Line::from(APPLY).width() {
        return None;
    }
    for show_all_scopes in [true, false] {
        let mut lines = option_lines(snapshot, show_all_scopes);
        let help = Line::from(format!("↑↓ move · {APPLY} · Esc cancel"));
        if help.width() <= usize::from(inner.width) {
            lines.push(help.style(style::muted()));
        } else {
            lines.push(Line::from(APPLY).style(style::muted()));
            lines.push(Line::from("↑↓ move · Esc cancel").style(style::muted()));
        }
        let picker = Paragraph::new(lines).wrap(Wrap { trim: false });
        let rows = picker.line_count(inner.width);
        if rows <= usize::from(inner.height) {
            // Keep the compact list in place as the selected description changes height.
            let height = if show_all_scopes {
                rows as u16 + 2
            } else {
                area.height
            };
            let overlay = area.centered(Constraint::Length(width), Constraint::Length(height));
            return Some((overlay, picker.block(block)));
        }
    }
    None
}

fn option_lines(snapshot: &PermissionPickerSnapshot, show_all_scopes: bool) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (index, option) in OPTIONS.iter().enumerate() {
        let selected = index == snapshot.selected;
        let current = option.approval == snapshot.current;
        let row_style = if selected {
            style::selected().add_modifier(Modifier::BOLD)
        } else if current {
            style::success().add_modifier(Modifier::BOLD)
        } else {
            style::body()
        };
        let pointer = if selected { ">" } else { " " };
        let marker = if current { "●" } else { " " };
        let mut row = Line::from(format!(
            "{pointer}{marker} {} / {}",
            option.value, option.title
        ));
        if show_all_scopes {
            row.push_span(" · ");
            row.push_span(option.scope);
        }
        lines.push(row.style(row_style));
    }
    if !show_all_scopes {
        let selected = OPTIONS[snapshot.selected];
        lines.push(Line::from(vec![
            Span::styled(format!("{} · ", selected.value), style::emphasis()),
            Span::raw(selected.scope),
        ]));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyEvent;

    fn screen(terminal: &mut Terminal<TestBackend>, picker: &PermissionPicker) -> String {
        terminal
            .draw(|frame| {
                render(frame, frame.area(), &picker.snapshot());
                style::apply_color_policy(frame.buffer_mut());
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        buffer
            .content()
            .chunks(buffer.area.width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn unwrapped(screen: &str) -> String {
        screen
            .split(['│', '\n', ' '])
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn end_keeps_full_scope_and_cancel_visible_after_shrinking() {
        let mut picker = PermissionPicker::new(SessionApproval::Ask);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        picker.key(KeyEvent::from(KeyCode::End));
        let wide = screen(&mut terminal, &picker);
        assert!(wide.contains(">  full"), "{wide}");
        let text = unwrapped(&wide);
        for option in OPTIONS {
            assert!(text.contains(option.scope), "{wide}");
        }
        terminal.backend_mut().resize(40, 10);
        let narrow = screen(&mut terminal, &picker);
        assert!(narrow.contains(">  full"), "{narrow}");
        assert!(narrow.contains("● ask"), "{narrow}");
        let text = unwrapped(&narrow);
        assert!(text.contains(OPTIONS[2].scope), "{narrow}");
        assert!(text.contains("Enter apply for this TUI"), "{narrow}");
        assert!(text.contains("Esc cancel"), "{narrow}");
        assert!(can_apply(
            terminal.backend().buffer().area,
            &picker.snapshot()
        ));
    }

    #[test]
    fn apply_requires_room_for_the_selected_scope_and_hints() {
        let mut picker = PermissionPicker::new(SessionApproval::Interactive);
        let mut terminal = Terminal::new(TestBackend::new(40, 9)).unwrap();
        let ask = screen(&mut terminal, &picker);
        assert!(ask.contains("Current: interactive"), "{ask}");
        assert!(unwrapped(&ask).contains(OPTIONS[0].scope), "{ask}");
        assert!(can_apply(
            terminal.backend().buffer().area,
            &picker.snapshot()
        ));

        picker.key(KeyEvent::from(KeyCode::End));
        let blocked = screen(&mut terminal, &picker);
        assert!(!can_apply(
            terminal.backend().buffer().area,
            &picker.snapshot()
        ));
        assert!(blocked.contains("Enter disabled"), "{blocked}");
        assert!(blocked.contains("Enlarge terminal"), "{blocked}");
        assert!(blocked.contains("Esc cancel"), "{blocked}");

        terminal.backend_mut().resize(40, 10);
        let restored = screen(&mut terminal, &picker);
        assert!(restored.contains(">  full"), "{restored}");
        assert!(restored.contains("Current: interactive"), "{restored}");
        assert!(can_apply(
            terminal.backend().buffer().area,
            &picker.snapshot()
        ));
    }

    #[test]
    fn picker_selects_only_the_three_explicit_modes() {
        let mut picker = PermissionPicker::new(SessionApproval::Ask);
        assert_eq!(picker.snapshot().selected, 0);
        assert!(matches!(
            picker.key(KeyEvent::from(KeyCode::Enter)),
            PermissionPickerKeyAction::Select(SessionApproval::Ask)
        ));
        picker.key(KeyEvent::from(KeyCode::Down));
        assert!(matches!(
            picker.key(KeyEvent::from(KeyCode::Enter)),
            PermissionPickerKeyAction::Select(SessionApproval::Auto)
        ));
    }
}
