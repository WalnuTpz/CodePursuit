use std::borrow::Cow;
use std::fmt::Write as _;

pub(crate) fn terminal_text(text: &str) -> Cow<'_, str> {
    let Some((start, _)) = text
        .char_indices()
        .find(|(_, character)| character.is_control() && !matches!(character, '\n' | '\t'))
    else {
        return Cow::Borrowed(text);
    };

    let mut displayed = String::with_capacity(text.len());
    displayed.push_str(&text[..start]);
    for character in text[start..].chars() {
        match character {
            '\n' | '\t' => displayed.push(character),
            '\r' => displayed.push_str("\\r"),
            character if character.is_control() => {
                write!(displayed, "\\u{{{:04X}}}", character as u32)
                    .expect("writing a terminal escape to a String cannot fail");
            }
            character => displayed.push(character),
        }
    }
    Cow::Owned(displayed)
}

pub(crate) fn single_line_terminal_text(text: &str) -> String {
    terminal_text(text)
        .replace('\n', "\\n")
        .replace('\t', "\\t")
}
