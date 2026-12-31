//! Exchange only the text with a foreground editor. The TUI owns the cursor,
//! selection and attachments throughout the handoff.

use rustix::fs::OFlags;
use rustix::termios::{OptionalActions, tcgetattr, tcsetattr};
use std::env;
use std::fs::{OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, ExitStatus};

pub(super) fn configured_editor() -> io::Result<Vec<String>> {
    for name in ["VISUAL", "EDITOR"] {
        let Some(value) = env::var_os(name) else {
            continue;
        };
        let value = value
            .to_str()
            .ok_or_else(|| io::Error::other(format!("{name} is not UTF-8.")))?;
        if !value.trim().is_empty() {
            return parse_editor(name, value);
        }
    }
    Err(io::Error::other("Set VISUAL or EDITOR to open an editor."))
}

fn parse_editor(name: &str, value: &str) -> io::Result<Vec<String>> {
    shlex::split(value)
        .filter(|args| args.first().is_some_and(|program| !program.is_empty()))
        .ok_or_else(|| io::Error::other(format!("Check the command and quotes in {name}.")))
}

// Run after suspending raw mode. Restore before crossterm takes the next
// snapshot, even when the child left echo off or was killed mid-edit.
pub(super) fn with_terminal<T>(run: impl FnOnce() -> io::Result<T>) -> io::Result<io::Result<T>> {
    let tty = io::stdin();
    let settings = tcgetattr(&tty)?;
    let result = run();
    tcsetattr(&tty, OptionalActions::Flush, &settings)?;
    Ok(result)
}

pub(super) struct DraftEdit {
    pub(super) text: io::Result<Option<String>>,
    pub(super) cleanup: io::Result<()>,
}

pub(super) fn edit(editor: &[String], input: &str, limit: usize) -> io::Result<DraftEdit> {
    // Editors can save by rename and leave backups next to the original.
    let directory = tempfile::Builder::new()
        .prefix("codepursuit-editor-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let path = directory.path().join("draft.md");
    let result = edit_file(&path, input, limit, |path| {
        Command::new(&editor[0])
            .args(&editor[1..])
            .arg(path)
            .status()
    });
    Ok(DraftEdit {
        text: result,
        cleanup: directory.close(),
    })
}

fn edit_file(
    path: &Path,
    input: &str,
    limit: usize,
    run: impl FnOnce(&Path) -> io::Result<ExitStatus>,
) -> io::Result<Option<String>> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(input.as_bytes())?;

    let status = run(path)?;
    if !status.success() {
        return Err(io::Error::other(format!("editor exited with {status}")));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("The editor did not leave a regular file."));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("edited input exceeds the {} KiB limit", limit / 1024),
        ));
    }
    if bytes == input.as_bytes() {
        return Ok(None);
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn quoted_program_and_arguments_are_separate_from_the_draft_path() {
        assert_eq!(
            parse_editor("VISUAL", r#""/tmp/中文 editor" --wait 'a b'"#).unwrap(),
            ["/tmp/中文 editor", "--wait", "a b"]
        );
        assert!(parse_editor("VISUAL", "'missing quote").is_err());
    }

    #[test]
    fn successful_exit_without_a_change_keeps_the_original_editor_state() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("draft.md");
        let result = edit_file(&path, "甲AB乙", 8, |path| {
            assert_eq!(fs::read_to_string(path)?, "甲AB乙");
            Ok(ExitStatus::from_raw(0))
        });
        assert_eq!(result.unwrap(), None);
    }

    #[test]
    fn accept_only_successful_saves_including_atomic_replacement() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("draft.md");
        let result = edit_file(&path, "before", 8, |path| {
            let new = path.with_extension("new");
            fs::write(&new, "甲AB乙")?;
            fs::rename(new, path)?;
            Ok(ExitStatus::from_raw(0))
        });
        assert_eq!(result.unwrap().as_deref(), Some("甲AB乙"));
        let result = edit_file(&root.path().join("other.md"), "before", 8, |path| {
            fs::write(path, "partial")?;
            Ok(ExitStatus::from_raw(7 << 8))
        });
        assert!(result.unwrap_err().to_string().contains('7'));
    }

    #[test]
    fn reject_replaced_links_invalid_text_and_oversized_results() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("draft.md");
        let result = edit_file(&path, "draft", 8, |path| {
            let other = path.with_extension("other");
            fs::write(&other, "other")?;
            fs::remove_file(path)?;
            symlink(other, path)?;
            Ok(ExitStatus::from_raw(0))
        });
        assert!(result.is_err());
        for (name, data) in [("binary", &[255][..]), ("large", "甲AB乙Z".as_bytes())] {
            let result = edit_file(&root.path().join(name), "draft", 8, |path| {
                fs::write(path, data)?;
                Ok(ExitStatus::from_raw(0))
            });
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
    }
}
