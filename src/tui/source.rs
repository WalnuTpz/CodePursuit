use super::{TuiAdapter, resume_terminal, suspend_terminal};
use super::{render, style};
use crate::input::image_transform::PngPreview;
use crate::owner::OwnerAction;
use crate::source_link::SourceLocation;
use crate::source_link::SourcePreview;
use crate::terminal_text::{single_line_terminal_text, terminal_text};
use crate::{RunExit, SessionRuntime};
use codepursuit_core::{InputAttachmentLineRange, InputAttachmentPath};
use codepursuit_protocol::ToolImageReference;
use codepursuit_storage::LocalInputMaterial;
use ratatui::Frame;
use ratatui::buffer::CellWidth;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use unicode_segmentation::UnicodeSegmentation;

static RETAINED_IMAGE_DIRECTORY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub(super) struct RetainedImageFiles {
    directory: Option<PrivateImageDirectory>,
    files: HashMap<(String, String), PathBuf>,
}

struct PrivateImageDirectory(PathBuf);

impl Drop for PrivateImageDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl RetainedImageFiles {
    pub(super) fn materialize(
        &mut self,
        image: &ToolImageReference,
        bytes: &[u8],
    ) -> Result<PathBuf, String> {
        let key = (image.digest.clone(), image.media_type.clone());
        if let Some(path) = self.files.get(&key) {
            return Ok(path.clone());
        }
        let extension = match image.media_type.as_str() {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            _ => return Err(format!("unsupported image MIME type {}", image.media_type)),
        };
        if self.directory.is_none() {
            self.directory = Some(PrivateImageDirectory(create_private_image_directory()?));
        }
        let directory = self
            .directory
            .as_ref()
            .expect("the private image directory was just created");
        let path = directory
            .0
            .join(format!("sha256-{}.{}", image.digest, extension));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| format!("create temporary image {}: {error}", path.display()))?;
        if let Err(error) = file.write_all(bytes).and_then(|()| file.flush()) {
            let _ = fs::remove_file(&path);
            return Err(format!("write temporary image {}: {error}", path.display()));
        }
        drop(file);
        if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(0o400)) {
            let _ = fs::remove_file(&path);
            return Err(format!(
                "make temporary image read-only {}: {error}",
                path.display()
            ));
        }
        self.files.insert(key, path.clone());
        Ok(path)
    }
}

fn create_private_image_directory() -> Result<PathBuf, String> {
    let parent = std::env::temp_dir();
    let sequence = RETAINED_IMAGE_DIRECTORY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "system clock predates the Unix epoch".to_owned())?
        .as_nanos();
    let path = parent.join(format!(
        "codepursuit-image-{}-{nanos:x}-{sequence:x}",
        std::process::id()
    ));
    let mut directory = fs::DirBuilder::new();
    directory.mode(0o700);
    directory.create(&path).map_err(|error| {
        format!(
            "create private temporary image directory {}: {error}",
            path.display()
        )
    })?;
    if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(0o700)) {
        let _ = fs::remove_dir(&path);
        return Err(format!(
            "set private temporary image directory permissions {}: {error}",
            path.display()
        ));
    }
    Ok(path)
}

impl TuiAdapter {
    fn source_body_rows(&self) -> usize {
        let Some(source) = self.source.as_ref() else {
            return 1;
        };
        let body = render::source_overlay_areas(self.terminal_area)[1];
        usize::from(source.body_height(body, self.notice.as_deref())).max(1)
    }

    pub(super) fn clamp_source_scroll(&mut self) {
        let body_rows = self.source_body_rows();
        if let Some(source) = &mut self.source {
            source.clamp_scroll(body_rows);
        }
    }

    pub(super) fn scroll_source_by(&mut self, amount: isize) {
        let body_rows = self.source_body_rows();
        if let Some(source) = &mut self.source {
            source.scroll_by(amount, body_rows);
        }
    }

    pub(super) fn open_source(&mut self, runtime: &SessionRuntime, target: &str) -> bool {
        let location = SourceLocation::parse(target, &self.disclosure.workspace.root);
        self.show_source_preview(runtime, location)
    }

    pub(super) fn open_source_link(&mut self, runtime: &SessionRuntime, target: &str) {
        let location = SourceLocation::parse_markdown(target, &self.disclosure.workspace.root);
        self.show_source_preview(runtime, location);
    }

    fn show_source_preview(
        &mut self,
        runtime: &SessionRuntime,
        location: Result<SourceLocation, String>,
    ) -> bool {
        let preview = location.and_then(|location| {
            SourcePreview::read(runtime.workspace_handle().as_ref(), location)
        });
        match preview {
            Ok(preview) => {
                self.selection = None;
                self.source = Some(SourcePanel::new(preview));
                self.clear_notice();
                true
            }
            Err(error) => {
                self.show_notice(format!("Could not open source: {error}"));
                false
            }
        }
    }

    pub(super) fn open_source_externally(
        &mut self,
        runtime: &SessionRuntime,
        target: &str,
    ) -> io::Result<bool> {
        let location = match SourceLocation::parse(target, &self.disclosure.workspace.root) {
            Ok(location) => location,
            Err(error) => {
                self.show_external_open_error(
                    target,
                    &error.to_string(),
                    "choose a regular file inside this Workspace",
                );
                return Ok(false);
            }
        };
        self.open_source_location_externally(runtime, location)
    }

    fn open_source_location_externally(
        &mut self,
        runtime: &SessionRuntime,
        location: SourceLocation,
    ) -> io::Result<bool> {
        let path = location.absolute_path(&self.disclosure.workspace.root);
        if let Err(error) = runtime.workspace_handle().read_bounded(&location.path, 0) {
            self.show_external_open_error(
                &path.display().to_string(),
                &error.to_string(),
                "choose a readable regular file inside this Workspace",
            );
            return Ok(false);
        }

        let opened = self.run_external_opener(&path)?;
        match opened {
            Ok(status) if status.success() => {
                self.show_notice("Handed the current Workspace file to xdg-open.".to_owned());
                Ok(true)
            }
            Ok(status) => {
                self.show_external_open_error(
                    &path.display().to_string(),
                    &status.to_string(),
                    "install or configure a system file opener, or open the path manually",
                );
                Ok(false)
            }
            Err(error) => {
                self.show_external_open_error(
                    &path.display().to_string(),
                    &format!("could not start xdg-open: {error}"),
                    "install or configure xdg-utils, or open the path manually",
                );
                Ok(false)
            }
        }
    }

    pub(super) fn open_tool_image(
        &mut self,
        runtime: &SessionRuntime,
        choice: super::ToolImageChoice,
    ) -> io::Result<()> {
        let image = &choice.reference;
        let bytes = match runtime.read_tool_image(image, choice.sensitivity) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.show_tool_image_message(
                    "Could not read selected tool image",
                    &choice,
                    None,
                    Some(&error.to_string()),
                    "Resolve the reported Session storage problem, then select this image again.",
                );
                return Ok(());
            }
        };
        let path = match self.retained_images.materialize(image, &bytes) {
            Ok(path) => path,
            Err(error) => {
                self.show_tool_image_message(
                    "Could not prepare selected tool image",
                    &choice,
                    None,
                    Some(&error),
                    "The image was not opened; inspect the retained Tool result and try again.",
                );
                return Ok(());
            }
        };
        let opened = self.run_external_opener(&path)?;
        match opened {
            Ok(status) if status.success() => self.show_tool_image_message(
                "Image handed to xdg-open",
                &choice,
                Some(&path),
                None,
                "This read-only temporary copy is removed when this TUI closes.",
            ),
            Ok(status) => self.show_tool_image_message(
                "Image viewer failed",
                &choice,
                Some(&path),
                Some(&status.to_string()),
                "Open this path manually before this TUI closes if you still need the image.",
            ),
            Err(error) => self.show_tool_image_message(
                "Image viewer could not start",
                &choice,
                Some(&path),
                Some(&format!("could not start xdg-open: {error}")),
                "Open this path manually before this TUI closes if you still need the image.",
            ),
        }
        Ok(())
    }

    fn run_external_opener(&mut self, path: &Path) -> io::Result<Result<ExitStatus, io::Error>> {
        let input_gate = Arc::clone(&self.input_gate);
        let terminal_gate = Arc::clone(&self.terminal_gate);
        let input_guard = input_gate.lock();
        let terminal_guard = terminal_gate
            .lock()
            .expect("TUI terminal gate lock poisoned");
        suspend_terminal(self.notifications.enabled())?;
        let opened = Command::new("xdg-open").arg(path).status();
        resume_terminal(self.notifications.enabled())?;
        self.notifications.reset_focus();
        self.mailbox.reset();
        drop(terminal_guard);
        drop(input_guard);
        Ok(opened)
    }

    fn show_tool_image_message(
        &mut self,
        title: &str,
        choice: &super::ToolImageChoice,
        path: Option<&Path>,
        reason: Option<&str>,
        next: &str,
    ) {
        let mut lines = vec![
            format!("Effect: {}", choice.effect_id.as_str()),
            format!("Image: {}", choice.ordinal + 1),
            format!("Digest: {}", choice.reference.digest),
            format!("MIME: {}", choice.reference.media_type),
            format!("Size: {} bytes", choice.reference.size_bytes),
        ];
        if let Some(path) = path {
            lines.push(format!("Path: {}", path.display()));
        }
        if let Some(reason) = reason {
            lines.push(format!("Reason: {reason}"));
        }
        lines.push(format!("Next: {next}"));
        self.clear_notice();
        self.source = Some(SourcePanel::message(title.to_owned(), lines));
    }

    fn show_external_open_error(&mut self, path: &str, reason: &str, next: &str) {
        self.clear_notice();
        self.source = Some(SourcePanel::message(
            "External open failed".to_owned(),
            vec![
                format!("Path: {path}"),
                format!("Reason: {reason}"),
                format!("Next: {next}"),
            ],
        ));
    }

    pub(super) fn source_key(
        &mut self,
        key: KeyEvent,
        runtime: &mut SessionRuntime,
    ) -> io::Result<OwnerAction<bool>> {
        if self.service_status.is_some() {
            return self.service_status_key(key, runtime);
        }
        if key.code == KeyCode::F(3) {
            return self.open_notice_details();
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('q') {
            return self.exit_or_interrupt(runtime, RunExit::Success);
        }
        let area = render::source_overlay_areas(self.terminal_area)[1];
        let body = self
            .source
            .as_ref()
            .expect("source key routing requires a panel")
            .content_areas(area, self.notice.as_deref())
            .1[1];
        if let Some(action) = self
            .source
            .as_mut()
            .and_then(|source| source.material_key(key, body))
        {
            match action {
                MaterialPanelAction::Refresh => {}
                MaterialPanelAction::Close => {
                    self.source = None;
                    self.clear_notice();
                }
                MaterialPanelAction::List => self.open_material_list(runtime),
                MaterialPanelAction::Open(id) => self.open_material(runtime, &id),
                MaterialPanelAction::Edit(id) => self.edit_material(runtime, &id)?,
                MaterialPanelAction::Select(id, start, end) => {
                    self.material_action(
                        runtime,
                        crate::input::MaterialCommand::Select {
                            id,
                            range: Some(crate::input::MaterialRange::Bytes {
                                start: u32::try_from(start).expect("material range fits u32"),
                                end: u32::try_from(end).expect("material range fits u32"),
                            }),
                        },
                    )?;
                    let bytes = self.selected_material_bytes();
                    if let Some(source) = &mut self.source {
                        source.set_material_selected_bytes(bytes);
                    }
                }
                MaterialPanelAction::Delete(id) => {
                    self.material_action(runtime, crate::input::MaterialCommand::Delete(id))?;
                    self.open_material_list(runtime);
                }
                MaterialPanelAction::Copy(text) => {
                    if let Some(payload) = super::selection::bounded_copy(&text) {
                        self.send_copy(payload)?;
                    }
                }
                MaterialPanelAction::EmptySelection => {
                    self.show_notice("Select a nonempty range before adding it.".to_owned());
                }
                MaterialPanelAction::Retry => self.retry_material(runtime),
                MaterialPanelAction::Discard => {
                    self.discard_material_candidate(runtime);
                    self.open_material_list(runtime);
                }
            }
            self.draw()?;
            return Ok(OwnerAction::Ignore);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return match key.code {
                KeyCode::Char('c') => {
                    self.source = None;
                    self.clear_notice();
                    self.draw()?;
                    Ok(OwnerAction::Ignore)
                }
                KeyCode::Char('l') => {
                    self.mailbox.reset();
                    self.draw()?;
                    Ok(OwnerAction::Ignore)
                }
                _ => Ok(OwnerAction::Ignore),
            };
        }
        let body_rows = self.source_body_rows();
        let page = isize::try_from(body_rows).unwrap();
        let source = self
            .source
            .as_mut()
            .expect("source key routing requires a panel");
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.source = None;
                self.clear_notice();
            }
            KeyCode::Up => source.scroll_by(-1, body_rows),
            KeyCode::Down => source.scroll_by(1, body_rows),
            KeyCode::PageUp => source.scroll_by(-page, body_rows),
            KeyCode::PageDown => source.scroll_by(page, body_rows),
            KeyCode::Home => source.scroll = 0,
            KeyCode::End => source.scroll = source.max_scroll(body_rows),
            KeyCode::Left => source.horizontal = source.horizontal.saturating_sub(4),
            KeyCode::Right => source.horizontal = source.horizontal.saturating_add(4),
            KeyCode::Char('e') if source.is_file() => {
                return self.edit_source(runtime).map(|()| OwnerAction::Ignore);
            }
            KeyCode::Char('v') if source.is_file() => {
                return self
                    .view_source_externally(runtime)
                    .map(|()| OwnerAction::Ignore);
            }
            _ => return Ok(OwnerAction::Ignore),
        }
        self.draw()?;
        Ok(OwnerAction::Ignore)
    }

    fn edit_source(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        let location = self
            .source
            .as_ref()
            .expect("source editor requires a panel")
            .file_preview()
            .expect("source editor requires a file preview")
            .location
            .clone();
        let root = self.disclosure.workspace.root.clone();
        let edited = self.with_editor_terminal(|editor| {
            let arguments = location.editor_arguments(editor, &root);
            Command::new(&editor[0]).args(arguments).status()
        })?;
        match edited {
            Ok(status) if status.success() => {
                match SourcePreview::read(runtime.workspace_handle().as_ref(), location) {
                    Ok(preview) => {
                        self.source = Some(SourcePanel::new(preview));
                        self.clear_notice();
                    }
                    Err(error) => {
                        self.show_notice(format!("Source preview not refreshed: {error}"))
                    }
                }
            }
            Ok(status) => self.show_notice(format!("Editor exited with {status}")),
            Err(error) => self.show_notice(format!("Could not open editor: {error}")),
        }
        self.draw()
    }

    fn view_source_externally(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        let location = self
            .source
            .as_ref()
            .expect("source viewer requires a panel")
            .file_preview()
            .expect("source viewer requires a file preview")
            .location
            .clone();
        self.open_source_location_externally(runtime, location)?;
        self.draw()
    }
}

#[derive(Clone)]
pub(super) struct SourcePanel {
    content: SourcePanelContent,
    pub(super) scroll: usize,
    pub(super) horizontal: u16,
}

#[derive(Clone)]
enum SourcePanelContent {
    File(Arc<SourcePreview>),
    Image {
        title: String,
        preview: Arc<PngPreview>,
    },
    Attachment {
        path: InputAttachmentPath,
        range: InputAttachmentLineRange,
        bytes: usize,
        lines: Arc<Vec<String>>,
    },
    Message {
        title: String,
        lines: Arc<Vec<String>>,
    },
    MaterialList {
        materials: Arc<Vec<LocalInputMaterial>>,
        rows: Arc<Vec<MaterialListRow>>,
        selected: usize,
        selected_bytes: usize,
        pending: Option<String>,
    },
    Material {
        id: String,
        text: Arc<str>,
        line_starts: Arc<Vec<usize>>,
        anchor: Option<usize>,
        cursor: usize,
        horizontal_offset: usize,
        selected_bytes: usize,
    },
}

#[derive(Clone)]
struct MaterialListRow {
    material_index: Option<usize>,
    label: String,
}

pub(super) enum MaterialPanelAction {
    Refresh,
    Close,
    List,
    Open(String),
    Edit(String),
    Select(String, usize, usize),
    Delete(String),
    Copy(String),
    EmptySelection,
    Retry,
    Discard,
}

impl SourcePanel {
    pub(super) fn image(title: String, preview: PngPreview) -> Self {
        Self {
            content: SourcePanelContent::Image {
                title,
                preview: Arc::new(preview),
            },
            scroll: 0,
            horizontal: 0,
        }
    }

    pub(super) fn material(id: String, text: Arc<str>, selected_bytes: usize) -> Self {
        let mut line_starts = vec![0];
        line_starts.extend(
            text.bytes()
                .enumerate()
                .filter_map(|(index, byte)| (byte == b'\n').then_some(index + 1)),
        );
        Self {
            content: SourcePanelContent::Material {
                id,
                text,
                line_starts: Arc::new(line_starts),
                anchor: None,
                cursor: 0,
                horizontal_offset: 0,
                selected_bytes,
            },
            scroll: 0,
            horizontal: 0,
        }
    }

    pub(super) fn material_list(
        materials: Vec<LocalInputMaterial>,
        selections: Vec<(String, usize, String)>,
        selected_bytes: usize,
        pending: Option<String>,
    ) -> Self {
        let mut by_material = std::collections::BTreeMap::<_, Vec<_>>::new();
        for (id, index, label) in selections {
            by_material.entry(id).or_default().push((index, label));
        }
        let mut rows = Vec::new();
        for (material_index, material) in materials.iter().enumerate() {
            rows.push(MaterialListRow {
                material_index: Some(material_index),
                label: format!(
                    "{} · {} bytes",
                    material.material_id,
                    material.source_blob.size_bytes()
                ),
            });
            if let Some(ranges) = by_material.remove(&material.material_id) {
                rows.extend(ranges.into_iter().map(|(index, label)| MaterialListRow {
                    material_index: Some(material_index),
                    label: format!("  #{index} {label}"),
                }));
            }
        }
        for (id, ranges) in by_material {
            rows.push(MaterialListRow {
                material_index: None,
                label: format!("{id} · selected source"),
            });
            rows.extend(ranges.into_iter().map(|(index, label)| MaterialListRow {
                material_index: None,
                label: format!("  #{index} {label}"),
            }));
        }
        Self {
            content: SourcePanelContent::MaterialList {
                materials: Arc::new(materials),
                rows: Arc::new(rows),
                selected: 0,
                selected_bytes,
                pending,
            },
            scroll: 0,
            horizontal: 0,
        }
    }

    pub(super) fn new(preview: SourcePreview) -> Self {
        Self {
            scroll: preview.location.line.saturating_sub(4),
            content: SourcePanelContent::File(Arc::new(preview)),
            horizontal: 0,
        }
    }

    pub(super) fn attachment(
        path: InputAttachmentPath,
        range: InputAttachmentLineRange,
        bytes: Vec<u8>,
    ) -> Self {
        let text = String::from_utf8(bytes).expect("line preview contains validated UTF-8");
        let byte_count = text.len();
        let lines = text.lines().map(str::to_owned).collect::<Vec<_>>();
        Self {
            content: SourcePanelContent::Attachment {
                path,
                range,
                bytes: byte_count,
                lines: Arc::new(lines),
            },
            scroll: 0,
            horizontal: 0,
        }
    }

    pub(super) fn message(title: String, lines: Vec<String>) -> Self {
        Self {
            content: SourcePanelContent::Message {
                title,
                lines: Arc::new(lines),
            },
            scroll: 0,
            horizontal: 0,
        }
    }

    fn file_preview(&self) -> Option<&Arc<SourcePreview>> {
        match &self.content {
            SourcePanelContent::File(preview) => Some(preview),
            SourcePanelContent::Attachment { .. }
            | SourcePanelContent::Image { .. }
            | SourcePanelContent::Message { .. }
            | SourcePanelContent::MaterialList { .. }
            | SourcePanelContent::Material { .. } => None,
        }
    }

    pub(super) fn is_file(&self) -> bool {
        self.file_preview().is_some()
    }

    fn line_count(&self) -> usize {
        match &self.content {
            SourcePanelContent::File(preview) => preview.lines.len(),
            SourcePanelContent::Image { .. } => 0,
            SourcePanelContent::Attachment { lines, .. } => lines.len(),
            SourcePanelContent::Message { lines, .. } => lines.len(),
            SourcePanelContent::MaterialList { rows, .. } => rows.len().max(1),
            SourcePanelContent::Material { line_starts, .. } => line_starts.len(),
        }
    }

    fn block(&self) -> Block<'static> {
        let title = match &self.content {
            SourcePanelContent::File(_) => "Source · current Workspace file".to_owned(),
            SourcePanelContent::Attachment { .. } => {
                "Attachment preview · selected text".to_owned()
            }
            SourcePanelContent::Message { title, .. } => title.clone(),
            SourcePanelContent::Image { title, .. } => single_line_terminal_text(title),
            SourcePanelContent::MaterialList { .. } => "Local materials".to_owned(),
            SourcePanelContent::Material { .. } => "Material · original text".to_owned(),
        };
        Block::default()
            .title(format!(" {title} "))
            .borders(Borders::ALL)
            .border_style(style::focus())
    }

    fn header_text(&self) -> String {
        match &self.content {
            SourcePanelContent::File(preview) => {
                let location = &preview.location;
                format!(
                    " {}:{}:{} · read only",
                    terminal_text(location.path.as_str()),
                    location.line,
                    location.column
                )
            }
            SourcePanelContent::Attachment {
                path, range, bytes, ..
            } => format!(
                " Lines L{}-L{} · {bytes} bytes · selected text\n Path: {}",
                range.start(),
                range.end(),
                terminal_text(path.as_str())
            ),
            SourcePanelContent::Message { .. } => {
                " Use ↑/↓ or PgUp/PgDn to read · ←/→ to pan · Esc returns to the previous view"
                    .to_owned()
            }
            SourcePanelContent::Image { preview, .. } => format!(
                " Image: {}×{} pixels · {} bytes · thumbnail: {}×{}",
                preview.source_width,
                preview.source_height,
                preview.source_bytes,
                preview.width,
                preview.height,
            ),
            SourcePanelContent::MaterialList {
                selected_bytes,
                pending,
                ..
            } => format!(
                " Selected in this input: {selected_bytes} bytes{}",
                pending
                    .as_ref()
                    .map(|pending| format!("\n Pending: {}", terminal_text(pending)))
                    .unwrap_or_default()
            ),
            SourcePanelContent::Material {
                id,
                text,
                anchor,
                cursor,
                selected_bytes,
                ..
            } => format!(
                " {} · {} bytes · selected in input: {selected_bytes} bytes · cursor: {cursor} · range: {} bytes",
                terminal_text(id),
                text.len(),
                anchor.map_or(0, |anchor| anchor.abs_diff(*cursor)),
            ),
        }
    }

    fn content_areas(&self, area: Rect, notice: Option<&str>) -> (String, [Rect; 3], bool) {
        let inner = self.block().inner(area);
        let header_text = self.header_text();
        let wrapped_header_height = Paragraph::new(header_text.as_str())
            .wrap(Wrap { trim: false })
            .line_count(inner.width.max(1))
            .max(1)
            .min(u16::MAX as usize) as u16;
        let footer_height = if let Some(notice) = notice {
            if matches!(
                self.content,
                SourcePanelContent::MaterialList { .. } | SourcePanelContent::Material { .. }
            ) {
                let notice_height = Paragraph::new(terminal_text(notice))
                    .wrap(Wrap { trim: false })
                    .line_count(inner.width.max(1))
                    .min(u16::MAX as usize) as u16;
                notice_height.saturating_add(1).min(
                    inner
                        .height
                        .saturating_sub(wrapped_header_height)
                        .saturating_sub(1),
                )
            } else {
                2
            }
        } else {
            1
        };
        let compact = matches!(
            &self.content,
            SourcePanelContent::Attachment { .. }
                | SourcePanelContent::Message { .. }
                | SourcePanelContent::Image { .. }
        ) && wrapped_header_height.saturating_add(footer_height) >= inner.height;
        let header_height = if compact {
            inner
                .height
                .saturating_sub(footer_height)
                .saturating_sub(1)
                .min(2)
        } else {
            wrapped_header_height
        };
        let areas = Layout::vertical([
            Constraint::Length(header_height),
            Constraint::Min(0),
            Constraint::Length(footer_height),
        ])
        .areas(inner);
        (header_text, areas, compact)
    }

    pub(super) fn body_height(&self, area: Rect, notice: Option<&str>) -> u16 {
        self.content_areas(area, notice).1[1].height
    }

    fn max_scroll(&self, visible_rows: usize) -> usize {
        self.line_count().saturating_sub(visible_rows.max(1))
    }

    fn clamp_scroll(&mut self, visible_rows: usize) {
        self.scroll = self.scroll.min(self.max_scroll(visible_rows));
    }

    pub(super) fn scroll_by(&mut self, amount: isize, visible_rows: usize) {
        self.scroll = self
            .scroll
            .saturating_add_signed(amount)
            .min(self.max_scroll(visible_rows));
    }

    pub(super) fn set_material_selected_bytes(&mut self, bytes: usize) {
        match &mut self.content {
            SourcePanelContent::MaterialList { selected_bytes, .. }
            | SourcePanelContent::Material { selected_bytes, .. } => *selected_bytes = bytes,
            _ => {}
        }
    }

    pub(super) fn material_key(
        &mut self,
        key: KeyEvent,
        body: Rect,
    ) -> Option<MaterialPanelAction> {
        match &mut self.content {
            SourcePanelContent::MaterialList {
                materials,
                rows,
                selected,
                ..
            } => {
                let page = usize::from(body.height.max(1));
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('g' | 'G'))
                {
                    return rows
                        .get(*selected)
                        .and_then(|row| row.material_index)
                        .and_then(|index| materials.get(index))
                        .map(|material| MaterialPanelAction::Edit(material.material_id.clone()))
                        .or(Some(MaterialPanelAction::Refresh));
                }
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => Some(MaterialPanelAction::Close),
                    KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                        let step = match key.code {
                            KeyCode::Up => -1,
                            KeyCode::Down => 1,
                            KeyCode::PageUp => -(page as isize),
                            _ => page as isize,
                        };
                        *selected = selected
                            .saturating_add_signed(step)
                            .min(rows.len().saturating_sub(1));
                        if *selected < self.scroll {
                            self.scroll = *selected;
                        } else if *selected >= self.scroll + page {
                            self.scroll = selected.saturating_sub(page - 1);
                        }
                        Some(MaterialPanelAction::Refresh)
                    }
                    KeyCode::Enter => rows
                        .get(*selected)
                        .and_then(|row| row.material_index)
                        .and_then(|index| materials.get(index))
                        .map(|material| MaterialPanelAction::Open(material.material_id.clone()))
                        .or(Some(MaterialPanelAction::Refresh)),
                    KeyCode::Delete => rows
                        .get(*selected)
                        .and_then(|row| row.material_index)
                        .and_then(|index| materials.get(index))
                        .map(|material| MaterialPanelAction::Delete(material.material_id.clone()))
                        .or(Some(MaterialPanelAction::Refresh)),
                    KeyCode::Char('r') => Some(MaterialPanelAction::Retry),
                    KeyCode::Char('d') => Some(MaterialPanelAction::Discard),
                    _ => Some(MaterialPanelAction::Refresh),
                }
            }
            SourcePanelContent::Material {
                id,
                text,
                line_starts,
                anchor,
                cursor,
                horizontal_offset,
                ..
            } => {
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    if key.code == KeyCode::Char('c') {
                        let (start, end) = anchor
                            .map(|anchor| (anchor.min(*cursor), anchor.max(*cursor)))
                            .filter(|(start, end)| start != end)
                            .unwrap_or((0, text.len()));
                        return Some(MaterialPanelAction::Copy(text[start..end].to_owned()));
                    }
                    if matches!(key.code, KeyCode::Char('g' | 'G')) {
                        return Some(MaterialPanelAction::Edit(id.clone()));
                    }
                    return None;
                }
                match key.code {
                    KeyCode::Esc => return Some(MaterialPanelAction::Close),
                    KeyCode::Char('l') => return Some(MaterialPanelAction::List),
                    KeyCode::Enter => {
                        return Some(match *anchor {
                            Some(anchor) if anchor != *cursor => MaterialPanelAction::Select(
                                id.clone(),
                                anchor.min(*cursor),
                                anchor.max(*cursor),
                            ),
                            _ => MaterialPanelAction::EmptySelection,
                        });
                    }
                    KeyCode::PageUp => {
                        self.scroll = self.scroll.saturating_sub(usize::from(body.height.max(1)));
                        return Some(MaterialPanelAction::Refresh);
                    }
                    KeyCode::PageDown => {
                        self.scroll = self
                            .scroll
                            .saturating_add(usize::from(body.height.max(1)))
                            .min(
                                line_starts
                                    .len()
                                    .saturating_sub(usize::from(body.height.max(1))),
                            );
                        return Some(MaterialPanelAction::Refresh);
                    }
                    KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Home
                    | KeyCode::End => {}
                    _ => return Some(MaterialPanelAction::Refresh),
                }
                let old_cursor = *cursor;
                let line = line_starts.partition_point(|start| *start <= old_cursor) - 1;
                let line_start = line_starts[line];
                let line_end = material_line_end(text, line_starts, line);
                *cursor = match key.code {
                    KeyCode::Left => super::previous_boundary(text, old_cursor),
                    KeyCode::Right => super::next_boundary(text, old_cursor),
                    KeyCode::Home => line_start,
                    KeyCode::End => line_end,
                    KeyCode::Up | KeyCode::Down => {
                        let next_line = if key.code == KeyCode::Up {
                            line.saturating_sub(1)
                        } else {
                            (line + 1).min(line_starts.len() - 1)
                        };
                        let column = material_display_width(&text[line_start..old_cursor]);
                        material_offset_at_column(text, line_starts, next_line, column)
                    }
                    _ => unreachable!(),
                };
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    anchor.get_or_insert(old_cursor);
                } else {
                    *anchor = None;
                }
                let new_line = line_starts.partition_point(|start| *start <= *cursor) - 1;
                let page = usize::from(body.height.max(1));
                if new_line < self.scroll {
                    self.scroll = new_line;
                } else if new_line >= self.scroll + page {
                    self.scroll = new_line.saturating_sub(page - 1);
                }
                let prefix = line_starts.len().to_string().len() + 5;
                let column = prefix + material_display_width(&text[line_starts[new_line]..*cursor]);
                if column < *horizontal_offset {
                    *horizontal_offset = column;
                } else if column >= *horizontal_offset + usize::from(body.width.max(1)) {
                    *horizontal_offset = column.saturating_sub(usize::from(body.width.max(1)) - 1);
                }
                Some(MaterialPanelAction::Refresh)
            }
            _ => None,
        }
    }

    pub(super) fn material_mouse(
        &mut self,
        mouse: MouseEvent,
        area: Rect,
        notice: Option<&str>,
    ) -> bool {
        let body = self.content_areas(area, notice).1[1];
        let SourcePanelContent::Material {
            text,
            line_starts,
            anchor,
            cursor,
            horizontal_offset,
            ..
        } = &mut self.content
        else {
            return false;
        };
        if !body.contains((mouse.column, mouse.row).into()) {
            return true;
        }
        let line = self.scroll + usize::from(mouse.row - body.y);
        if line >= line_starts.len() {
            return true;
        }
        let prefix = line_starts.len().to_string().len() + 5;
        let column =
            (usize::from(mouse.column - body.x) + *horizontal_offset).saturating_sub(prefix);
        let position = material_offset_at_column(text, line_starts, line, column);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                *anchor = Some(position);
                *cursor = position;
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                if anchor.is_some() =>
            {
                *cursor = position
            }
            _ => {}
        }
        true
    }

    fn render_material_body(&self, frame: &mut Frame<'_>, body: Rect) {
        let rows: Vec<Line<'_>> = match &self.content {
            SourcePanelContent::MaterialList { rows, selected, .. } => {
                if rows.is_empty() {
                    vec![Line::from(" No local materials")]
                } else {
                    rows.iter()
                        .enumerate()
                        .skip(self.scroll)
                        .take(body.height as usize)
                        .map(|(index, row)| {
                            let marker = if index == *selected { "›" } else { " " };
                            Line::from(format!(" {marker} {}", terminal_text(&row.label),))
                        })
                        .collect()
                }
            }
            SourcePanelContent::Material {
                text,
                line_starts,
                anchor,
                cursor,
                horizontal_offset,
                ..
            } => {
                let digits = line_starts.len().to_string().len();
                let selection = anchor.map(|anchor| (anchor.min(*cursor), anchor.max(*cursor)));
                line_starts
                    .iter()
                    .enumerate()
                    .skip(self.scroll)
                    .take(body.height as usize)
                    .map(|(line, start)| {
                        let end = material_line_end(text, line_starts, line);
                        let mut spans = vec![Span::styled(
                            format!("  {:>digits$} │ ", line + 1),
                            style::muted(),
                        )];
                        if let Some((selection_start, selection_end)) = selection
                            && selection_start < end
                            && selection_end > *start
                        {
                            let selected_start = selection_start.max(*start);
                            let selected_end = selection_end.min(end);
                            spans.push(Span::raw(&text[*start..selected_start]));
                            spans.push(Span::styled(
                                &text[selected_start..selected_end],
                                style::selected(),
                            ));
                            spans.push(Span::raw(&text[selected_end..end]));
                        } else if *cursor >= *start && *cursor <= end {
                            spans.push(Span::raw(&text[*start..*cursor]));
                            let cursor_end = super::next_boundary(text, *cursor).min(end);
                            let cursor_text = if cursor_end == *cursor {
                                " "
                            } else {
                                &text[*cursor..cursor_end]
                            };
                            spans.push(Span::styled(cursor_text, style::selected()));
                            spans.push(Span::raw(&text[cursor_end..end]));
                        } else {
                            spans.push(Span::raw(&text[*start..end]));
                        }
                        material_window(spans, *horizontal_offset, usize::from(body.width))
                    })
                    .collect()
            }
            _ => return,
        };
        let paragraph = Paragraph::new(rows);
        let paragraph = if matches!(&self.content, SourcePanelContent::Material { .. }) {
            paragraph
        } else {
            paragraph.scroll((0, self.horizontal))
        };
        frame.render_widget(paragraph, body);
    }

    pub(super) fn render(&self, frame: &mut Frame<'_>, area: Rect, notice: Option<&str>) {
        frame.render_widget(Clear, area);
        let mut block = self.block();
        if notice.is_some() {
            block = block.title_bottom(" F3 details ");
        }
        let (header_text, [header_area, body, footer], compact) = self.content_areas(area, notice);
        frame.render_widget(block, area);
        if let SourcePanelContent::Attachment { path, .. } = &self.content
            && compact
        {
            let (metadata, _) = header_text
                .split_once('\n')
                .expect("attachment header contains metadata and path");
            let [metadata_area, path_area] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(header_area);
            frame.render_widget(
                Paragraph::new(metadata).style(style::emphasis()),
                metadata_area,
            );
            let path = format!(" Path: {}", single_line_terminal_text(path.as_str()));
            frame.render_widget(
                Paragraph::new(path)
                    .scroll((0, self.horizontal))
                    .style(style::emphasis()),
                path_area,
            );
        } else {
            let header = Paragraph::new(header_text).wrap(Wrap { trim: false });
            frame.render_widget(header.style(style::emphasis()), header_area);
        }
        if let SourcePanelContent::Image { preview, .. } = &self.content {
            let no_color = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
            let (width, height) = render_image_body(frame, body, preview, no_color);
            let mode = if no_color { "grayscale" } else { "color" };
            let mut lines = Vec::new();
            if let Some(notice) = notice {
                lines.push(Line::styled(terminal_text(notice), style::warning()));
            }
            lines.push(Line::styled(
                format!(" Display: {width}×{height} pixels · {mode} · Esc back"),
                style::muted(),
            ));
            frame.render_widget(Paragraph::new(lines), footer);
            return;
        }
        if matches!(
            self.content,
            SourcePanelContent::MaterialList { .. } | SourcePanelContent::Material { .. }
        ) {
            self.render_material_body(frame, body);
            let mut lines = Vec::new();
            if let Some(notice) = notice {
                lines.push(Line::styled(terminal_text(notice), style::warning()));
            }
            lines.push(Line::styled(
                match self.content {
                    SourcePanelContent::MaterialList { .. } => {
                        " ↑↓ move · Enter open · Ctrl+G edit copy · Del delete · r retry · d discard"
                    }
                    SourcePanelContent::Material { .. } => {
                        " Shift+arrows/mouse select · Enter add · Ctrl+G edit copy · Ctrl+C copy · l list"
                    }
                    _ => unreachable!(),
                },
                style::muted(),
            ));
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), footer);
            return;
        }
        let (source_lines, source_line, source_range, plain_lines) = match &self.content {
            SourcePanelContent::File(preview) => {
                (&preview.lines, Some(preview.location.line), None, false)
            }
            SourcePanelContent::Attachment { range, lines, .. } => {
                (lines.as_ref(), None, Some(range.start()), false)
            }
            SourcePanelContent::Message { lines, .. } => (lines.as_ref(), None, None, true),
            SourcePanelContent::Image { .. }
            | SourcePanelContent::MaterialList { .. }
            | SourcePanelContent::Material { .. } => {
                unreachable!()
            }
        };
        let digits = match source_range {
            Some(start) => start
                .saturating_add(source_lines.len().saturating_sub(1) as u32)
                .to_string()
                .len(),
            None => source_lines.len().to_string().len(),
        };
        let rows: Vec<Line<'_>> = source_lines
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(body.height as usize)
            .map(|(offset, source)| {
                if plain_lines {
                    return Line::from(single_line_terminal_text(source));
                }
                let (line, selected) = match (source_line, source_range) {
                    (Some(selected), None) => (offset + 1, offset + 1 == selected),
                    (None, Some(start)) => (start as usize + offset, false),
                    _ => unreachable!("source panel content supplies one line-number mode"),
                };
                Line::from(vec![
                    Span::styled(
                        format!("{} {:>digits$} │ ", if selected { "›" } else { " " }, line),
                        if selected {
                            style::focus()
                        } else {
                            style::muted()
                        },
                    ),
                    Span::styled(
                        terminal_text(source),
                        if selected {
                            style::body().add_modifier(Modifier::BOLD)
                        } else {
                            style::body()
                        },
                    ),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(rows).scroll((0, self.horizontal)), body);
        let mut footer_lines = Vec::new();
        if let Some(notice) = notice {
            footer_lines.push(Line::styled(terminal_text(notice), style::warning()));
        }
        footer_lines.push(Line::styled(
            match &self.content {
                SourcePanelContent::File(_) => {
                    " ↑↓/PgUp/PgDn read · ←→ pan · e editor · v viewer · Esc back"
                }
                SourcePanelContent::Attachment { .. } if compact => {
                    " ↑↓/Pg scroll · ←→ pan path/text · wheel scroll · Esc back · Ctrl+Q exit"
                }
                SourcePanelContent::Attachment { .. } => {
                    " ↑↓/PgUp/PgDn scroll · ←→ pan · wheel scroll · Esc back · Ctrl+Q exit"
                }
                SourcePanelContent::Message { .. } => {
                    " ↑↓/PgUp/PgDn scroll · ←→ pan · Esc return to command"
                }
                SourcePanelContent::Image { .. }
                | SourcePanelContent::MaterialList { .. }
                | SourcePanelContent::Material { .. } => {
                    unreachable!()
                }
            },
            style::muted(),
        ));
        frame.render_widget(Paragraph::new(footer_lines), footer);
    }
}

fn image_display_size(preview: &PngPreview, area: Rect) -> (u32, u32) {
    let max_width = u32::from(area.width);
    let max_height = u32::from(area.height) * 2;
    if max_width == 0 || max_height == 0 {
        return (0, 0);
    }
    let (width, height) = (u64::from(preview.width), u64::from(preview.height));
    let (max_width, max_height) = (u64::from(max_width), u64::from(max_height));
    if width <= max_width && height <= max_height {
        return (width as u32, height as u32);
    }
    let size = if width * max_height >= height * max_width {
        (max_width, ((height * max_width + width / 2) / width).max(1))
    } else {
        (
            ((width * max_height + height / 2) / height).max(1),
            max_height,
        )
    };
    (size.0 as u32, size.1 as u32)
}

fn image_pixel(preview: &PngPreview, x: u32, y: u32, width: u32, height: u32) -> [u8; 3] {
    let source_x =
        ((u64::from(2 * x + 1) * u64::from(preview.width)) / u64::from(2 * width)) as usize;
    let source_y =
        ((u64::from(2 * y + 1) * u64::from(preview.height)) / u64::from(2 * height)) as usize;
    let offset = (source_y * preview.width as usize + source_x) * 4;
    let pixel = &preview.rgba[offset..offset + 4];
    let alpha = u32::from(pixel[3]);
    let checker = if (x / 4 + y / 4).is_multiple_of(2) {
        192
    } else {
        112
    };
    let composite = |component: u8| {
        ((u32::from(component) * alpha + checker * (255 - alpha) + 127) / 255) as u8
    };
    [
        composite(pixel[0]),
        composite(pixel[1]),
        composite(pixel[2]),
    ]
}

fn render_image_body(
    frame: &mut Frame<'_>,
    area: Rect,
    preview: &PngPreview,
    no_color: bool,
) -> (u32, u32) {
    let (width, height) = image_display_size(preview, area);
    if width == 0 || height == 0 {
        return (width, height);
    }
    const GRAYSCALE: &[u8] = b" .:-=+*#%@";
    for row in 0..height.div_ceil(2) {
        for x in 0..width {
            let upper = image_pixel(preview, x, row * 2, width, height);
            let lower = if row * 2 + 1 < height {
                image_pixel(preview, x, row * 2 + 1, width, height)
            } else {
                let checker = if (x / 4 + (row * 2 + 1) / 4).is_multiple_of(2) {
                    192
                } else {
                    112
                };
                [checker; 3]
            };
            let cell = &mut frame.buffer_mut()[(area.x + x as u16, area.y + row as u16)];
            if no_color {
                let brightness = |rgb: [u8; 3]| {
                    (54 * u32::from(rgb[0]) + 183 * u32::from(rgb[1]) + 19 * u32::from(rgb[2]))
                        / 256
                };
                let value = if row * 2 + 1 < height {
                    (brightness(upper) + brightness(lower)) / 2
                } else {
                    brightness(upper)
                };
                let symbol = GRAYSCALE[(value as usize * (GRAYSCALE.len() - 1)) / 255] as char;
                cell.set_char(symbol)
                    .set_fg(Color::Reset)
                    .set_bg(Color::Reset);
            } else {
                cell.set_symbol("▀")
                    .set_fg(Color::Rgb(upper[0], upper[1], upper[2]))
                    .set_bg(Color::Rgb(lower[0], lower[1], lower[2]));
            }
        }
    }
    (width, height)
}

fn material_line_end(text: &str, starts: &[usize], line: usize) -> usize {
    starts.get(line + 1).map_or(text.len(), |next| next - 1)
}

fn material_display_grapheme(grapheme: &str) -> Cow<'_, str> {
    if grapheme == "\t" {
        Cow::Borrowed("\\t")
    } else {
        terminal_text(grapheme)
    }
}

fn material_display_width(text: &str) -> usize {
    text.graphemes(true)
        .map(|grapheme| {
            let displayed = material_display_grapheme(grapheme);
            displayed
                .graphemes(true)
                .map(|symbol| usize::from(symbol.cell_width()))
                .sum::<usize>()
        })
        .sum()
}

fn material_window(spans: Vec<Span<'_>>, horizontal: usize, width: usize) -> Line<'static> {
    let mut visible: Vec<Span<'static>> = Vec::new();
    let mut column = 0;
    let window_end = horizontal + width;
    let mut append = |text: &str, style: Style| {
        if let Some(span) = visible.last_mut().filter(|span| span.style == style) {
            span.content.to_mut().push_str(text);
        } else {
            visible.push(Span::styled(text.to_owned(), style));
        }
    };
    'spans: for span in spans {
        for grapheme in span.content.graphemes(true) {
            let displayed = material_display_grapheme(grapheme);
            for symbol in displayed.graphemes(true) {
                let symbol_end = column + usize::from(symbol.cell_width());
                let visible_start = column.max(horizontal);
                let visible_end = symbol_end.min(window_end);
                if visible_start < visible_end {
                    if visible_start == column && visible_end == symbol_end {
                        append(symbol, span.style);
                    } else {
                        for _ in visible_start..visible_end {
                            append(" ", span.style);
                        }
                    }
                }
                column = symbol_end;
                if column >= window_end {
                    break 'spans;
                }
            }
        }
    }
    Line::from(visible)
}

fn material_offset_at_column(text: &str, starts: &[usize], line: usize, column: usize) -> usize {
    let start = starts[line];
    let end = material_line_end(text, starts, line);
    let mut used = 0;
    for (offset, grapheme) in text[start..end].grapheme_indices(true) {
        let width = material_display_width(grapheme);
        if used + width > column {
            return start + offset;
        }
        used += width;
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_link::SourceLocation;
    use ratatui::style::Color;
    use ratatui::{Terminal, backend::TestBackend};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    fn image_preview() -> PngPreview {
        PngPreview {
            rgba: vec![
                255, 0, 0, 255, 255, 255, 255, 255, 0, 0, 255, 0, 0, 0, 0, 255,
            ],
            source_bytes: 1234,
            source_width: 800,
            source_height: 600,
            width: 2,
            height: 2,
        }
    }

    #[test]
    fn image_panel_paints_half_blocks_with_alpha_and_shares_preview() {
        let panel = SourcePanel::image("Image preview".into(), image_preview());
        let clone = panel.clone();
        let (
            SourcePanelContent::Image {
                preview: original, ..
            },
            SourcePanelContent::Image {
                preview: copied, ..
            },
        ) = (&panel.content, &clone.content)
        else {
            panic!("image panels must retain their preview")
        };
        assert!(Arc::ptr_eq(original, copied));

        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        let area = Rect::new(0, 0, 60, 10);
        let body = panel.content_areas(area, None).1[1];
        terminal
            .draw(|frame| {
                panel.render(frame, frame.area(), None);
                render_image_body(frame, body, original, false);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let first = &buffer[(body.x, body.y)];
        assert_eq!(first.symbol(), "▀");
        assert_eq!(first.fg, Color::Rgb(255, 0, 0));
        assert_eq!(first.bg, Color::Rgb(192, 192, 192));
        let second = &buffer[(body.x + 1, body.y)];
        assert_eq!(second.fg, Color::Rgb(255, 255, 255));
        assert_eq!(second.bg, Color::Rgb(0, 0, 0));
        let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("Image preview"));
        assert!(text.contains("800×600"));
        assert!(text.contains("1234 bytes"));
        assert!(text.contains("Display: 2×2"));
        assert!(text.contains("Esc back"));
    }

    #[test]
    fn image_grayscale_and_narrow_viewport_sample_the_thumbnail() {
        let mut preview = image_preview();
        preview.rgba[12..16].copy_from_slice(&[255, 255, 255, 255]);
        assert_eq!(image_display_size(&preview, Rect::new(0, 0, 1, 1)), (1, 1));
        assert_eq!(
            image_display_size(&preview, Rect::new(0, 0, 20, 10)),
            (2, 2)
        );
        let mut terminal = Terminal::new(TestBackend::new(2, 1)).unwrap();
        terminal
            .draw(|frame| {
                assert_eq!(
                    render_image_body(frame, Rect::new(0, 0, 2, 1), &preview, true),
                    (2, 2)
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        for cell in &buffer.content {
            assert_ne!(cell.symbol(), "▀");
            assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
        }
        assert_ne!(buffer[(0, 0)].symbol(), buffer[(1, 0)].symbol());
    }

    #[test]
    fn retained_image_copy_is_private_reused_and_removed_with_its_guard() {
        let image = ToolImageReference {
            digest: "a".repeat(64),
            size_bytes: 4,
            media_type: "image/png".to_owned(),
        };
        let mut retained = RetainedImageFiles::default();
        let path = retained.materialize(&image, b"PNG!").unwrap();
        let directory = path.parent().unwrap().to_path_buf();
        let repeated = retained.materialize(&image, b"different").unwrap();

        assert_eq!(path, repeated);
        assert_eq!(fs::read(&path).unwrap(), b"PNG!");
        assert_eq!(fs::metadata(&directory).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o400);

        drop(retained);
        assert!(!directory.exists());
    }

    #[test]
    fn source_links_use_rendered_coordinates_and_keep_navigation_local() {
        use crate::owner::OwnerAdapter;
        use crate::tui::{TuiInput, render, tests::adapter};
        use crate::{ProductConfig, ProductViewContent};
        use codepursuit_protocol::{AssistantItemId, ModelAttemptId};
        use ratatui::crossterm::event::{Event, MouseButton, MouseEvent, MouseEventKind};
        use std::fs;

        let root = std::env::temp_dir().join(format!(
            "codepursuit-source-click-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("source.rs"), "first\n目标行\nlast\n").unwrap();
        let config =
            ProductConfig::from_json(include_str!("../../examples/config.v2.json")).unwrap();
        let descriptor = codepursuit_storage::SessionDescriptor::new(
            config.provider_target().clone(),
            r#"{"schema_version":1}"#,
        )
        .unwrap();
        let mut runtime = SessionRuntime::create(
            root.join("runtime.db"),
            &root,
            config.session_id().clone(),
            config.workspace_id().clone(),
            &descriptor,
            crate::BuiltinToolPolicy::ReadOnly,
            crate::SessionApproval::Deny,
            crate::WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();
        let cursor = runtime.cursor();
        let mut adapter = adapter(&["placeholder"]);
        Arc::make_mut(&mut adapter.disclosure).workspace.root = root.clone();
        Arc::make_mut(&mut adapter.view).items[0].content = ProductViewContent::Assistant {
            turn_id: codepursuit_protocol::TurnId::new("source-turn").unwrap(),
            attempt_id: ModelAttemptId::new("source-attempt").unwrap(),
            assistant_item_id: AssistantItemId::new("source-answer").unwrap(),
            text: "[第一段很长的中文源码链接 **目标**](source.rs#L2) 后面文字\n\n[第二个](source.rs:3)".to_owned(),
        };
        adapter.insert("keep draft");
        let draft_cursor = adapter.input_cursor;
        let mut renderer =
            render::Renderer::with_interactions(Arc::clone(&adapter.mailbox.interactions));
        let mut terminal = Terminal::new(TestBackend::new(28, 15)).unwrap();
        // Both wrapping and scrolling must keep hit locations on the painted text.
        for scroll_back in [0, 3] {
            adapter.scroll_back = scroll_back;
            adapter.draw().unwrap();
            let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
            terminal
                .draw(|frame| renderer.render(frame, &snapshot))
                .unwrap();
            let surface = adapter.current_selection_surface().unwrap();
            assert!(surface.links.len() >= 2);
            for link in &surface.links {
                let text: String = (link.area.x..link.area.right())
                    .map(|column| terminal.backend().buffer()[(column, link.area.y)].symbol())
                    .collect();
                assert!(
                    !text.trim().is_empty(),
                    "link must hit painted text: {link:?}"
                );
                assert_eq!(
                    surface.link_at(link.area.x, link.area.y),
                    Some(link.target.as_ref())
                );
            }
        }
        let surface = adapter.current_selection_surface().unwrap();
        let link = surface
            .links
            .iter()
            .find(|link| link.target.as_ref() == "source.rs#L2")
            .unwrap();
        adapter.selection = Some(crate::tui::selection::SelectionState::begin(
            Arc::clone(&surface),
            surface.point(link.area.x, link.area.y).unwrap(),
        ));
        adapter
            .key_action(
                KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
                &mut runtime,
            )
            .unwrap();
        assert!(
            adapter.selection.is_some(),
            "redraw must retain the selection"
        );
        adapter
            .key_action(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut runtime,
            )
            .unwrap();
        assert!(adapter.selection.is_none());
        assert_eq!(adapter.input.as_str(), "keep draft");
        let action = adapter
            .action(
                TuiInput::Terminal(Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: link.area.x,
                    row: link.area.y,
                    modifiers: KeyModifiers::CONTROL,
                })),
                &mut runtime,
            )
            .unwrap();
        assert!(matches!(action, OwnerAction::Ignore));
        assert_eq!(
            adapter
                .source
                .as_ref()
                .unwrap()
                .file_preview()
                .unwrap()
                .location
                .line,
            2
        );
        for event in [
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Event::Paste("hidden mutation".to_owned()),
            Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        ] {
            assert!(matches!(
                adapter
                    .action(TuiInput::Terminal(event), &mut runtime)
                    .unwrap(),
                OwnerAction::Ignore
            ));
        }
        assert_eq!(adapter.input.as_str(), "keep draft");
        assert_eq!(adapter.input_cursor, draft_cursor);
        adapter
            .key_action(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut runtime,
            )
            .unwrap();
        assert!(adapter.source.is_none());
        fs::write(root.join("price rules.py"), "first\nspace\n").unwrap();
        fs::write(root.join("price%20rules.py"), "first\npercent\n").unwrap();
        let ProductViewContent::Assistant { text, .. } =
            &mut Arc::make_mut(&mut adapter.view).items[0].content
        else {
            unreachable!()
        };
        *text = "[space](price%20rules.py#L2) [percent](price%2520rules.py#L2)".to_owned();
        adapter.scroll_back = 0;
        let mut renderer =
            render::Renderer::with_interactions(Arc::clone(&adapter.mailbox.interactions));
        let mut terminal = Terminal::new(TestBackend::new(90, 20)).unwrap();
        for (target, path, marker) in [
            ("price%20rules.py#L2", "price rules.py", "space"),
            ("price%2520rules.py#L2", "price%20rules.py", "percent"),
        ] {
            adapter.draw().unwrap();
            let snapshot = adapter.mailbox.slot.lock().unwrap().latest.take().unwrap();
            terminal
                .draw(|frame| renderer.render(frame, &snapshot))
                .unwrap();
            let surface = adapter.current_selection_surface().unwrap();
            let link = surface
                .links
                .iter()
                .find(|l| l.target.as_ref() == target)
                .unwrap();
            adapter
                .action(
                    TuiInput::Terminal(Event::Mouse(MouseEvent {
                        kind: MouseEventKind::Down(MouseButton::Left),
                        column: link.area.x,
                        row: link.area.y,
                        modifiers: KeyModifiers::CONTROL,
                    })),
                    &mut runtime,
                )
                .unwrap();
            let preview = adapter.source.as_ref().unwrap().file_preview().unwrap();
            assert_eq!(preview.location.path.as_str(), path);
            assert_eq!(preview.location.line, 2);
            assert_eq!(preview.lines[1], marker);
            adapter
                .key_action(
                    KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                    &mut runtime,
                )
                .unwrap();
        }
        assert!(adapter.open_source(&runtime, "price%20rules.py:2"));
        assert_eq!(
            adapter
                .source
                .as_ref()
                .unwrap()
                .file_preview()
                .unwrap()
                .lines[1],
            "percent"
        );
        adapter
            .key_action(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &mut runtime,
            )
            .unwrap();
        assert!(!adapter.open_source(&runtime, "missing.rs:2"));
        assert!(adapter.notice.as_ref().unwrap().contains("missing.rs"));
        assert_eq!(runtime.cursor(), cursor);
        drop(runtime);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn material_long_single_line_end_shows_tail_and_preserves_selection_copy() {
        let marker = "END_MARKER";
        let suffix = format!("界\t🙂{marker}");
        let original = format!("{}{suffix}", "a".repeat(70_000));
        let mut panel = SourcePanel::material(
            "long-line".to_owned(),
            Arc::<str>::from(original.as_str()),
            0,
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let area = Rect::new(0, 0, 80, 24);
        let body = panel.content_areas(area, None).1[1];

        assert!(matches!(
            panel.material_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), body),
            Some(MaterialPanelAction::Refresh)
        ));
        let SourcePanelContent::Material { cursor, .. } = &panel.content else {
            panic!("the material panel must remain open");
        };
        assert_eq!(*cursor, original.len());
        terminal
            .draw(|frame| panel.render(frame, frame.area(), None))
            .unwrap();
        let body = panel.content_areas(area, None).1[1];
        let buffer = terminal.backend().buffer();
        let visible: String = (body.x..body.right())
            .map(|column| buffer[(column, body.y)].symbol())
            .collect();
        assert!(
            visible.contains(marker),
            "End must show the long material's tail; visible row: {visible:?}"
        );

        for _ in marker.chars() {
            assert!(matches!(
                panel.material_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT), body),
                Some(MaterialPanelAction::Refresh)
            ));
        }
        terminal
            .draw(|frame| panel.render(frame, frame.area(), None))
            .unwrap();
        let body = panel.content_areas(area, None).1[1];
        let buffer = terminal.backend().buffer();
        let marker_column = (body.x..body.right())
            .find(|column| buffer[(*column, body.y)].symbol() == "E")
            .expect("the selected tail marker must remain visible");
        for (offset, character) in marker.chars().enumerate() {
            let cell = &buffer[(marker_column + offset as u16, body.y)];
            assert_eq!(cell.symbol(), character.to_string());
            assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
            assert!(
                cell.modifier.contains(Modifier::REVERSED),
                "selected marker must be reversed"
            );
        }
        let Some(MaterialPanelAction::Copy(copied)) = panel.material_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            body,
        ) else {
            panic!("Ctrl+C must copy the selected material");
        };
        assert_eq!(copied, marker);
        let Some(MaterialPanelAction::Select(id, start, end)) =
            panel.material_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), body)
        else {
            panic!("Enter must select the highlighted material");
        };
        assert_eq!(id, "long-line");
        assert_eq!(
            (start, end),
            (original.len() - marker.len(), original.len())
        );

        let suffix_column = (body.x..body.right())
            .find(|column| buffer[(*column, body.y)].symbol() == "界")
            .expect("the multilingual suffix must remain visible");
        let end_column = marker_column + marker.len() as u16;
        assert!(end_column < body.right(), "the end cursor must be visible");
        for (kind, column) in [
            (MouseEventKind::Down(MouseButton::Left), suffix_column),
            (MouseEventKind::Drag(MouseButton::Left), end_column),
            (MouseEventKind::Up(MouseButton::Left), end_column),
        ] {
            assert!(panel.material_mouse(
                MouseEvent {
                    kind,
                    column,
                    row: body.y,
                    modifiers: KeyModifiers::NONE,
                },
                area,
                None,
            ));
        }
        let Some(MaterialPanelAction::Copy(copied)) = panel.material_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            body,
        ) else {
            panic!("Ctrl+C must copy the mouse-selected material");
        };
        assert_eq!(copied, suffix);
        let Some(MaterialPanelAction::Select(id, start, end)) =
            panel.material_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), body)
        else {
            panic!("Enter must select the mouse-selected material");
        };
        assert_eq!(id, "long-line");
        assert_eq!(
            (start, end),
            (original.len() - suffix.len(), original.len())
        );
    }

    #[test]
    fn source_panel_positions_the_target_and_escapes_file_controls() {
        let preview = SourcePreview {
            location: SourceLocation::parse("src/main.rs:5", Path::new("/work")).unwrap(),
            lines: (1..=8).map(|line| format!("line {line}\x1b[2J")).collect(),
        };
        let panel = SourcePanel::new(preview);
        assert_eq!(panel.scroll, 1);
        let mut terminal = Terminal::new(TestBackend::new(65, 12)).unwrap();
        terminal
            .draw(|frame| panel.render(frame, frame.area(), None))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("src/main.rs:5:1"));
        assert!(text.contains("› 5 │ line 5\\u{001B}[2J"), "{text}");
        assert!(!text.contains('\x1b'));
    }
}
