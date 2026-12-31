use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};
use std::sync::OnceLock;

pub(super) fn body() -> Style {
    Style::default().fg(Color::Reset).bg(Color::Reset)
}

pub(super) fn muted() -> Style {
    // ANSI black and bright black can both match the terminal background.
    // Keep secondary text at normal contrast without changing its background.
    Style::default().fg(Color::Reset)
}

pub(super) fn border() -> Style {
    Style::default().fg(Color::DarkGray)
}

pub(super) fn emphasis() -> Style {
    Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}

pub(super) fn success() -> Style {
    Style::default().fg(Color::Green)
}

pub(super) fn warning() -> Style {
    body().add_modifier(Modifier::BOLD)
}

pub(super) fn error() -> Style {
    Style::default().fg(Color::Red)
}

pub(super) fn focus() -> Style {
    emphasis()
}

pub(super) fn selected() -> Style {
    body()
        .add_modifier(Modifier::REVERSED)
        .remove_modifier(Modifier::DIM)
}

pub(super) fn added() -> Style {
    Style::default().fg(Color::Green)
}

pub(super) fn removed() -> Style {
    Style::default().fg(Color::Red)
}

pub(super) fn apply_color_policy(buffer: &mut Buffer) {
    static NO_COLOR: OnceLock<bool> = OnceLock::new();
    if *NO_COLOR.get_or_init(|| std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()))
    {
        strip_colors(buffer);
    }
}

fn strip_colors(buffer: &mut Buffer) {
    for cell in &mut buffer.content {
        cell.set_fg(Color::Reset).set_bg(Color::Reset);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    #[test]
    fn stripping_colors_keeps_selection_and_syntax_modifiers() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        buffer[(0, 0)].set_symbol("x").set_style(
            Style::default()
                .fg(Color::Indexed(4))
                .bg(Color::Rgb(10, 20, 30))
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        );
        buffer[(1, 0)].set_symbol("y").set_style(selected());

        strip_colors(&mut buffer);

        let syntax = &buffer[(0, 0)];
        assert_eq!((syntax.fg, syntax.bg), (Color::Reset, Color::Reset));
        assert!(
            syntax
                .modifier
                .contains(Modifier::BOLD | Modifier::UNDERLINED)
        );
        let selected = &buffer[(1, 0)];
        assert_eq!((selected.fg, selected.bg), (Color::Reset, Color::Reset));
        assert!(selected.modifier.contains(Modifier::REVERSED));
    }
}
