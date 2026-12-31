use codepursuit_core::WorkspaceRelativePathV1;
use codepursuit_platform::ManagedWorkspace;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScreenLink {
    pub(crate) area: ratatui::layout::Rect,
    pub(crate) target: Arc<str>,
}

const MAX_SOURCE_PREVIEW_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceLocation {
    pub(crate) path: WorkspaceRelativePathV1,
    pub(crate) line: usize,
    pub(crate) column: usize,
}

impl SourceLocation {
    /// Local commands take literal filenames, including percent signs.
    pub(crate) fn parse(target: &str, workspace_root: &Path) -> Result<Self, String> {
        Self::parse_target(target, workspace_root, false)
    }

    pub(crate) fn parse_markdown(target: &str, workspace_root: &Path) -> Result<Self, String> {
        Self::parse_target(target, workspace_root, true)
    }

    fn parse_target(target: &str, workspace_root: &Path, markdown: bool) -> Result<Self, String> {
        if target.contains("://") {
            return Err("Expected a local Workspace file link".to_owned());
        }
        let (path, line, column) = if let Some((path, fragment)) = target.rsplit_once('#') {
            let line = fragment
                .strip_prefix('L')
                .ok_or("Source links use #L12 or #L12-L18 line anchors")?;
            let line = if let Some((first, last)) = line.split_once('-') {
                let first = positive_position(first)?;
                let last = positive_position(last.strip_prefix('L').unwrap_or(last))?;
                if last < first {
                    return Err("Source link line range is reversed".to_owned());
                }
                first
            } else {
                positive_position(line)?
            };
            (path, line, 1)
        } else if let Some((prefix, last)) = target.rsplit_once(':') {
            let last = positive_position(last)?;
            if let Some((path, line)) = prefix.rsplit_once(':') {
                (path, positive_position(line)?, last)
            } else {
                (prefix, last, 1)
            }
        } else {
            (target, 1, 1)
        };
        // Split the anchor first. An encoded '#' belongs to the filename.
        let path = if markdown {
            percent_encoding::percent_decode_str(path)
                .decode_utf8()
                .map_err(|_| "Source link path is not UTF-8")?
        } else {
            std::borrow::Cow::Borrowed(path)
        };
        if path.is_empty() || path.chars().any(char::is_control) || path.contains("://") {
            return Err("Expected a local Workspace file link".to_owned());
        }
        let path = Path::new(path.as_ref());
        let relative = if path.is_absolute() {
            path.strip_prefix(workspace_root)
                .map_err(|_| "Source link is outside this Workspace")?
        } else {
            path
        };
        let relative = relative
            .to_str()
            .ok_or("Source link path is not UTF-8")?
            .trim_start_matches("./");
        let path = WorkspaceRelativePathV1::new(relative)
            .map_err(|_| "Source link must name a file inside this Workspace")?;
        Ok(Self { path, line, column })
    }

    pub(crate) fn absolute_path(&self, workspace_root: &Path) -> PathBuf {
        workspace_root.join(self.path.as_str())
    }

    pub(crate) fn editor_arguments(&self, editor: &[String], root: &Path) -> Vec<String> {
        let path = self.absolute_path(root).to_string_lossy().into_owned();
        let name = Path::new(&editor[0])
            .file_name()
            .and_then(|name| name.to_str());
        let mut arguments = editor[1..].to_vec();
        match name {
            Some("code" | "code-insiders" | "codium") => {
                arguments.push("--goto".to_owned());
                arguments.push(format!("{path}:{}:{}", self.line, self.column));
            }
            Some("vi" | "vim" | "nvim" | "nano" | "emacs") => {
                arguments.push(format!("+{}", self.line));
                arguments.push(path);
            }
            _ => arguments.push(path),
        }
        arguments
    }
}

fn positive_position(text: &str) -> Result<usize, String> {
    text.parse::<usize>()
        .ok()
        .filter(|position| *position > 0)
        .ok_or_else(|| "Source link line and column must be positive integers".to_owned())
}

pub(crate) struct SourcePreview {
    pub(crate) location: SourceLocation,
    pub(crate) lines: Vec<String>,
}

impl SourcePreview {
    pub(crate) fn read(
        workspace: &ManagedWorkspace,
        location: SourceLocation,
    ) -> Result<Self, String> {
        let file = workspace
            .read_bounded(&location.path, MAX_SOURCE_PREVIEW_BYTES)
            .map_err(|error| format!("{}: {error}", location.path.as_str()))?;
        if file.was_truncated() {
            return Err(format!(
                "{} exceeds the 1 MiB preview limit; open it in your editor",
                location.path.as_str()
            ));
        }
        let text = std::str::from_utf8(file.bytes())
            .map_err(|_| format!("{} is not UTF-8 text", location.path.as_str()))?;
        let lines: Vec<String> = text
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
            .collect();
        if location.line > lines.len() {
            return Err(format!(
                "{} has {} lines; this link points to line {}",
                location.path.as_str(),
                lines.len(),
                location.line
            ));
        }
        Ok(Self { location, lines })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_protocol::WorkspaceId;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn explicit_workspace_links_preserve_file_and_position() {
        let root = Path::new("/work/project");
        let location = SourceLocation::parse("./src/设计 note.rs#L12-L18", root).unwrap();
        assert_eq!(location.path.as_str(), "src/设计 note.rs");
        assert_eq!((location.line, location.column), (12, 1));
        let location = SourceLocation::parse("/work/project/src/main.rs:12:4", root).unwrap();
        assert_eq!(location.path.as_str(), "src/main.rs");
        assert_eq!((location.line, location.column), (12, 4));
        for target in [
            "../outside",
            "/work/project-other/file",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "src/main.rs#L0",
            "src/main.rs\x1b",
        ] {
            assert!(SourceLocation::parse(target, root).is_err(), "{target:?}");
        }
    }

    #[test]
    fn markdown_source_paths_decode_once_before_workspace_validation() {
        let root = Path::new("/work/project");
        for (target, expected) in [
            ("src/price%20rules.py#L2", "src/price rules.py"),
            ("src/price rules.py#L2", "src/price rules.py"),
            ("src/price%2520rules.py#L2", "src/price%20rules.py"),
            ("src/%E8%AE%BE%E8%AE%A1%23a.rs#L2", "src/设计#a.rs"),
        ] {
            let source = SourceLocation::parse_markdown(target, root).unwrap();
            assert_eq!(source.path.as_str(), expected);
            assert_eq!(source.line, 2);
        }
        let literal = SourceLocation::parse("src/price%20rules.py:2", root).unwrap();
        assert_eq!(literal.path.as_str(), "src/price%20rules.py");
        for invalid in [
            "%2E%2E/outside",
            "src/%0Anote.rs",
            "src/%ff.rs",
            "file%3A%2F%2F%2Fetc/passwd",
        ] {
            assert!(
                SourceLocation::parse_markdown(invalid, root).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn editor_paths_are_single_arguments_and_goto_is_editor_specific() {
        let root = Path::new("/work/project");
        let location = SourceLocation::parse("src/设计 $(echo nope).rs:12:4", root).unwrap();
        assert_eq!(
            location.editor_arguments(&["code".to_owned(), "--wait".to_owned()], root),
            [
                "--wait",
                "--goto",
                "/work/project/src/设计 $(echo nope).rs:12:4"
            ]
        );
        assert_eq!(
            location.editor_arguments(&["nvim".to_owned()], root),
            ["+12", "/work/project/src/设计 $(echo nope).rs"]
        );
        assert_eq!(
            location.editor_arguments(&["my-editor".to_owned()], root),
            ["/work/project/src/设计 $(echo nope).rs"]
        );
    }

    #[test]
    fn preview_reads_the_current_file_through_the_existing_workspace_boundary() {
        let directory =
            std::env::temp_dir().join(format!("codepursuit-source-preview-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                fs::remove_dir_all(&self.0).unwrap();
            }
        }
        let _cleanup = Cleanup(directory.clone());
        fs::write(directory.join("source.rs"), "first\n第二行\n").unwrap();
        let workspace =
            ManagedWorkspace::open(&directory, WorkspaceId::new("source-preview").unwrap())
                .unwrap();
        let location = SourceLocation::parse("source.rs#L2", &directory).unwrap();
        let preview = SourcePreview::read(&workspace, location.clone()).unwrap();
        assert_eq!(preview.lines[preview.location.line - 1], "第二行");
        fs::write(directory.join("source.rs"), "first\nchanged\n").unwrap();
        assert_eq!(
            SourcePreview::read(&workspace, location).unwrap().lines[1],
            "changed"
        );
        symlink("/etc/passwd", directory.join("outside")).unwrap();
        assert!(
            SourcePreview::read(
                &workspace,
                SourceLocation::parse("outside", &directory).unwrap()
            )
            .is_err()
        );
        assert!(
            SourcePreview::read(
                &workspace,
                SourceLocation::parse("source.rs:99", &directory).unwrap()
            )
            .is_err()
        );
    }
}
