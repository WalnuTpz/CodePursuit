use crate::session_catalog::{
    CatalogCompletion, CatalogPosition, MatchingPage, ProjectCatalogSource, ProjectPage,
    ProjectPickerResult, ProjectPosition, ProjectSessionKey, SessionCatalogController,
};
use crate::terminal_text::{single_line_terminal_text, terminal_text};
use codepursuit_protocol::SessionId;
use codepursuit_storage::{SessionCatalogEntry, SessionResumePreview};
use ratatui::backend::Backend;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const ROW_HEIGHT: u16 = 3;
const PROJECT_ROW_HEIGHT: u16 = 3;

/// A local Session together with its configured canonical Workspace root.
/// Session IDs can be repeated across different project catalogs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectSessionEntry {
    workspace_root: PathBuf,
    session: SessionCatalogEntry,
}

impl ProjectSessionEntry {
    fn new(workspace_root: PathBuf, session: SessionCatalogEntry) -> Self {
        Self {
            workspace_root,
            session,
        }
    }
}

pub fn session_description(session: &SessionCatalogEntry) -> String {
    let latest = session.latest_input_preview();
    if let Some(name) = session.name() {
        let name = single_line_terminal_text(name);
        if latest.is_some() && latest != session.first_input_preview() {
            return format!("{name} · {}", request_description(session, latest));
        }
        return name;
    }
    request_description(session, latest.or_else(|| session.first_input_preview()))
}

fn request_description(session: &SessionCatalogEntry, input: Option<&str>) -> String {
    match input {
        Some(input) => {
            let text = terminal_text(input)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if text.is_empty() {
                "(empty request text)".to_owned()
            } else {
                text
            }
        }
        None if session.lineage().is_some() => "(fork · no new request)".to_owned(),
        None => "(no requests yet)".to_owned(),
    }
}

fn session_status(session: &SessionCatalogEntry) -> String {
    let mut labels = Vec::new();
    if session.has_draft() {
        labels.push("Draft".to_owned());
    }
    if session.queued_inputs() > 0 {
        labels.push(format!("{} queued", session.queued_inputs()));
    }
    if session.recovered_inputs() > 0 {
        labels.push(format!("{} recovered", session.recovered_inputs()));
    }
    let state = match session.last_event_kind() {
        Some("ToolApprovalRequested") => "Approval needed",
        Some("RecoveryRequired") => "Recovery required",
        Some("TurnInterrupted") => "Interrupted",
        Some("TurnFailed") => "Failed",
        Some("LocalShellOutcomeCommitted" | "ReviewOutcomeCommitted") => {
            match session.last_local_outcome() {
                Some("Applied") => "",
                Some("Failed") => "Failed",
                Some("Cancelled" | "TimedOut") => "Interrupted",
                _ => "Outcome unknown",
            }
        }
        Some("TurnCommitted" | "ContextCompacted" | "FailedContextCompactionRecorded") | None => "",
        Some(_) => "Unfinished",
    };
    if !state.is_empty() {
        labels.push(state.to_owned());
    }
    labels.join(" · ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PickerAction {
    Continue,
    Cancel,
    Select(SessionId),
    Preview(usize, SessionId),
    AllProjects,
    Browse(CatalogPosition),
    CancelPending,
}

#[derive(Clone)]
struct Paging {
    loading: bool,
    loading_selection: Option<SessionId>,
    preview_pending: bool,
    has_previous: bool,
    has_next: bool,
    error: Option<String>,
}

#[derive(Clone)]
pub(crate) struct SessionPicker {
    catalog: Arc<Vec<SessionCatalogEntry>>,
    current: SessionId,
    selection: IndexPicker,
    projects_enabled: bool,
    paging: Option<Paging>,
}

impl SessionPicker {
    pub(crate) fn new(sessions: Vec<SessionCatalogEntry>, current: SessionId) -> Self {
        let selection = IndexPicker::new(PickerCatalog::Sessions(&sessions, &current));
        Self {
            catalog: Arc::new(sessions),
            current,
            selection,
            projects_enabled: false,
            paging: None,
        }
    }

    pub(crate) fn paged(current: SessionId) -> Self {
        let mut picker = Self::new(Vec::new(), current.clone());
        picker.paging = Some(Paging {
            loading: true,
            loading_selection: Some(current),
            preview_pending: false,
            has_previous: false,
            has_next: false,
            error: None,
        });
        picker
    }

    pub(crate) fn query(&self) -> &str {
        &self.selection.query
    }

    fn begin_search(&mut self, selected: Option<SessionId>) {
        let paging = self.paging.as_mut().expect("paged picker");
        paging.loading = true;
        paging.loading_selection = selected;
        paging.preview_pending = false;
        paging.error = None;
        self.catalog = Arc::new(Vec::new());
        self.selection.selected = 0;
    }

    pub(crate) fn complete(&mut self, completion: CatalogCompletion) {
        match completion {
            CatalogCompletion::Page(result) => match result {
                Ok(MatchingPage {
                    entries,
                    selected,
                    has_previous,
                    has_next,
                }) => {
                    self.catalog = Arc::new(entries);
                    self.selection.selected = selected;
                    let paging = self.paging.as_mut().expect("paged picker");
                    paging.loading = false;
                    paging.loading_selection = None;
                    paging.has_previous = has_previous;
                    paging.has_next = has_next;
                    paging.error = None;
                }
                Err(error) => {
                    let paging = self.paging.as_mut().expect("paged picker");
                    paging.loading = false;
                    paging.error = Some(error);
                }
            },
            CatalogCompletion::Preview { index, result } => {
                self.paging.as_mut().expect("paged picker").preview_pending = false;
                self.set_preview(index, result);
            }
            CatalogCompletion::ProjectPage(_) | CatalogCompletion::ProjectPreview { .. } => {
                unreachable!("ordinary catalog completion")
            }
        }
    }

    pub(crate) fn key(&mut self, key: KeyEvent, area: Rect) -> PickerAction {
        if let Some(action) = self.selection.preview_key(key, area) {
            return match action {
                IndexPickerAction::Cancel => PickerAction::Cancel,
                _ => PickerAction::Continue,
            };
        }
        if self.projects_enabled
            && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
            && key.code == KeyCode::Char('a')
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            return PickerAction::AllProjects;
        }
        if self.paging.is_some() {
            return self.paged_key(key, area);
        }
        let catalog = PickerCatalog::Sessions(self.catalog.as_slice(), &self.current);
        let page_size = picker_list_capacity(area.height.saturating_sub(3));
        match self.selection.key(key, page_size, catalog) {
            IndexPickerAction::Continue => PickerAction::Continue,
            IndexPickerAction::Cancel => PickerAction::Cancel,
            IndexPickerAction::Select(index) => {
                PickerAction::Select(self.catalog[index].session_id().clone())
            }
            IndexPickerAction::Preview(index) => {
                PickerAction::Preview(index, self.catalog[index].session_id().clone())
            }
        }
    }

    fn paged_key(&mut self, key: KeyEvent, area: Rect) -> PickerAction {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return PickerAction::Continue;
        }
        let paging = self.paging.as_ref().expect("paged picker");
        if paging.preview_pending {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('q') {
                return PickerAction::Cancel;
            }
            if matches!(key.code, KeyCode::Esc | KeyCode::F(3))
                || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c'))
            {
                self.paging.as_mut().expect("paged picker").preview_pending = false;
                return PickerAction::CancelPending;
            }
            return PickerAction::Continue;
        }
        if key.code == KeyCode::Esc
            || (key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('c' | 'q')))
        {
            if key.code == KeyCode::Esc && !self.selection.query.is_empty() {
                let preferred = self.selected_session();
                self.selection.query.clear();
                self.begin_search(preferred.clone());
                return PickerAction::Browse(CatalogPosition::First { preferred });
            }
            return PickerAction::Cancel;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return PickerAction::Continue;
        }
        if key.code == KeyCode::Backspace {
            let preferred = self.selected_session();
            if pop_last_grapheme(&mut self.selection.query) {
                self.begin_search(preferred.clone());
                return PickerAction::Browse(CatalogPosition::First { preferred });
            }
            return PickerAction::Continue;
        }
        if let KeyCode::Char(character) = key.code
            && !character.is_control()
        {
            let preferred = self.selected_session();
            self.selection.query.push(character);
            self.begin_search(preferred.clone());
            return PickerAction::Browse(CatalogPosition::First { preferred });
        }
        let paging = self.paging.as_ref().expect("paged picker");
        if paging.loading || paging.error.is_some() {
            return PickerAction::Continue;
        }
        let matches = filtered_session_indices(self.catalog.as_slice(), &self.selection.query);
        let selected = self.selection.selected.min(matches.len().saturating_sub(1));
        let Some(&index) = matches.get(selected) else {
            return PickerAction::Continue;
        };
        let amount = picker_list_capacity(area.height.saturating_sub(3)).max(1);
        let position = match key.code {
            KeyCode::Up if selected > 0 => {
                self.selection.selected = selected - 1;
                None
            }
            KeyCode::PageUp if selected >= amount => {
                self.selection.selected = selected - amount;
                None
            }
            KeyCode::Up | KeyCode::PageUp if paging.has_previous => Some(
                CatalogPosition::Previous(self.catalog[matches[0]].session_id().clone()),
            ),
            KeyCode::Up | KeyCode::PageUp => {
                self.selection.selected = 0;
                None
            }
            KeyCode::Down if selected + 1 < matches.len() => {
                self.selection.selected = selected + 1;
                None
            }
            KeyCode::PageDown if selected + amount < matches.len() => {
                self.selection.selected = selected + amount;
                None
            }
            KeyCode::Down | KeyCode::PageDown if paging.has_next => Some(CatalogPosition::Next(
                self.catalog[*matches.last().expect("nonempty page")]
                    .session_id()
                    .clone(),
            )),
            KeyCode::Down | KeyCode::PageDown => {
                self.selection.selected = matches.len() - 1;
                None
            }
            KeyCode::Home => Some(CatalogPosition::First { preferred: None }),
            KeyCode::End => Some(CatalogPosition::Last),
            KeyCode::Enter => {
                return PickerAction::Select(self.catalog[index].session_id().clone());
            }
            KeyCode::F(3) => {
                let id = self.catalog[index].session_id().clone();
                self.paging.as_mut().expect("paged picker").preview_pending = true;
                return PickerAction::Preview(index, id);
            }
            _ => None,
        };
        if let Some(position) = position {
            self.begin_search(self.selected_session());
            PickerAction::Browse(position)
        } else {
            PickerAction::Continue
        }
    }

    fn selected_session(&self) -> Option<SessionId> {
        if let Some(paging) = &self.paging
            && (paging.loading || paging.error.is_some())
        {
            return paging.loading_selection.clone();
        }
        let matches = filtered_session_indices(self.catalog.as_slice(), &self.selection.query);
        matches
            .get(self.selection.selected)
            .map(|&index| self.catalog[index].session_id().clone())
    }

    pub(crate) fn set_preview(
        &mut self,
        index: usize,
        result: Result<Option<SessionResumePreview>, String>,
    ) {
        self.selection.set_preview(
            PickerCatalog::Sessions(self.catalog.as_slice(), &self.current),
            index,
            result,
        );
    }

    pub(crate) fn paste(&mut self, text: &str) -> PickerAction {
        if let Some(paging) = &self.paging {
            if self.selection.preview.is_some() || paging.preview_pending {
                return PickerAction::Continue;
            }
            let preferred = self.selected_session();
            let before = self.selection.query.len();
            self.selection
                .query
                .extend(text.chars().filter(|character| !character.is_control()));
            if self.selection.query.len() != before {
                self.begin_search(preferred.clone());
                return PickerAction::Browse(CatalogPosition::First { preferred });
            }
            return PickerAction::Continue;
        }
        self.selection.paste(
            text,
            PickerCatalog::Sessions(self.catalog.as_slice(), &self.current),
        );
        PickerAction::Continue
    }

    pub(crate) fn render(&self, frame: &mut Frame<'_>) {
        self.selection.render(
            frame,
            PickerCatalog::Sessions(self.catalog.as_slice(), &self.current),
        );
        if let Some(paging) = &self.paging
            && self.selection.preview.is_none()
        {
            let area = frame.area();
            let header = Rect::new(area.x, area.y, area.width, u16::from(area.height > 0));
            frame.render_widget(Clear, header);
            let status = if paging.loading {
                "Searching…".to_owned()
            } else if paging.preview_pending {
                "Loading preview…".to_owned()
            } else if paging.error.is_some() {
                "Could not read Sessions".to_owned()
            } else {
                format!(
                    "{} on page{}{}",
                    self.catalog.len(),
                    if paging.has_previous {
                        " · earlier ↑"
                    } else {
                        ""
                    },
                    if paging.has_next { " · more ↓" } else { "" }
                )
            };
            frame.render_widget(
                Paragraph::new(format!(" CodePursuit  Resume session · {status} "))
                    .style(Style::default().fg(Color::White).bg(Color::DarkGray)),
                header,
            );
            if paging.loading || paging.preview_pending || paging.error.is_some() {
                let list = Rect::new(
                    area.x,
                    area.y.saturating_add(2).min(area.bottom()),
                    area.width,
                    area.height.saturating_sub(3),
                );
                frame.render_widget(Clear, list);
                let message = paging
                    .error
                    .as_ref()
                    .map(|error| format!(" Could not read Sessions: {}", terminal_text(error)))
                    .unwrap_or_else(|| {
                        if paging.preview_pending {
                            " Loading preview…".to_owned()
                        } else {
                            " Searching Sessions…".to_owned()
                        }
                    });
                frame.render_widget(Paragraph::new(message).wrap(Wrap { trim: false }), list);
            }
        }
        if self.projects_enabled && self.selection.preview.is_none() {
            let area = frame.area();
            let footer = Rect::new(
                area.x,
                area.bottom().saturating_sub(1),
                area.width,
                u16::from(area.height > 0),
            );
            frame.render_widget(Clear, footer);
            frame.render_widget(
                Paragraph::new(
                    " Ctrl+A: all projects · F3 preview · Enter resume · Esc/Ctrl+C cancel ",
                )
                .style(Style::default().fg(Color::DarkGray)),
                footer,
            );
        }
    }

    pub(crate) fn enable_projects(&mut self) {
        self.projects_enabled = true;
    }
}

#[derive(Clone, Copy)]
enum PickerCatalog<'a> {
    Sessions(&'a [SessionCatalogEntry], &'a SessionId),
    Projects(&'a [ProjectSessionEntry]),
}

impl PickerCatalog<'_> {
    fn initial_selection(self) -> usize {
        match self {
            Self::Sessions(sessions, current) => filtered_session_indices(sessions, "")
                .iter()
                .position(|&index| sessions[index].session_id() == current)
                .unwrap_or(0),
            Self::Projects(_) => 0,
        }
    }

    fn filtered_indices(self, query: &str) -> Vec<usize> {
        match self {
            Self::Sessions(sessions, _) => filtered_session_indices(sessions, query),
            Self::Projects(entries) => filtered_project_session_indices(entries, query),
        }
    }

    fn preview_body(
        self,
        index: usize,
        result: Result<Option<SessionResumePreview>, String>,
    ) -> String {
        let (session, root) = match self {
            Self::Sessions(sessions, _) => (&sessions[index], None),
            Self::Projects(entries) => (
                &entries[index].session,
                Some(entries[index].workspace_root.as_path()),
            ),
        };
        let mut body = format!(
            "Name: {}\nSession: {}\n",
            single_line_terminal_text(session.name().unwrap_or("(unnamed)")),
            single_line_terminal_text(session.session_id().as_str()),
        );
        if let Some(root) = root {
            body.push_str(&format!(
                "Root: {}\n",
                single_line_terminal_text(&root.to_string_lossy())
            ));
        }
        body.push_str(&format!(
            "Model: {} · revision {} · cursor {}\n",
            single_line_terminal_text(session.model().unwrap_or("(unknown)")),
            session.revision().0,
            session.cursor().0,
        ));
        let status = session_status(session);
        if !status.is_empty() {
            body.push_str(&format!("{status}\n"));
        }
        match result {
            Ok(Some(preview)) => {
                if let Some(check) = preview.check {
                    let conclusion = single_line_terminal_text(
                        check.conclusion.as_deref().unwrap_or("no conclusion"),
                    );
                    let result = match check.background_state.as_deref() {
                        Some("exited") => {
                            let code = check
                                .background_exit_code
                                .map_or_else(|| "unknown".to_owned(), |code| code.to_string());
                            format!("{conclusion} · exit {code} · background")
                        }
                        Some(state) => format!("background · {}", single_line_terminal_text(state)),
                        None => conclusion,
                    };
                    body.push_str(&format!(
                        "Last recorded check: {result} · {}\n",
                        single_line_terminal_text(&check.command)
                    ));
                } else {
                    body.push_str("No recorded check.\n");
                }
                // Repeated prompts can have different replies. Deduplicate only the text.
                let same_text = preview.latest.as_deref() == Some(preview.first.text.as_str());
                if let Some(latest) = &preview.latest {
                    body.push_str("\nLatest request:\n");
                    if latest.is_empty() {
                        body.push_str("(Empty request text.)");
                    } else {
                        body.push_str(&terminal_text(latest));
                    }
                    body.push_str("\n\nReply to this request:\n");
                    match preview.reply {
                        Some(reply) => body.push_str(&terminal_text(&reply)),
                        None => body.push_str("(No committed reply.)"),
                    }
                }
                if !same_text {
                    body.push_str("\nFirst request:\n");
                    if preview.first.text.is_empty() {
                        body.push_str("(Empty first request.)");
                    } else {
                        body.push_str(&terminal_text(&preview.first.text));
                    }
                    if preview.first.truncated {
                        body.push_str("\n\n[First request preview truncated at 8192 characters.]");
                    }
                }
            }
            Ok(None) => body.push_str("(No local user request.)"),
            Err(error) => {
                body.push_str("Could not read session preview: ");
                body.push_str(&terminal_text(&error));
            }
        }
        body
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexPickerAction {
    Continue,
    Cancel,
    Select(usize),
    Preview(usize),
}

#[derive(Clone)]
struct PreviewPage {
    body: Arc<String>,
    scroll: u16,
}

impl PreviewPage {
    fn body_area(area: Rect) -> Rect {
        let [_, body, _] = area.layout(&Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ]));
        body
    }

    fn scroll_limit(&self, area: Rect) -> u16 {
        let body = Self::body_area(area);
        if body.width == 0 || body.height == 0 {
            return 0;
        }
        Paragraph::new(self.body.as_str())
            .wrap(Wrap { trim: false })
            .line_count(body.width)
            .saturating_sub(usize::from(body.height))
            .min(usize::from(u16::MAX)) as u16
    }

    fn render(&self, frame: &mut Frame<'_>) {
        let area = frame.area();
        let [header, body, footer] = area.layout(&Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ]));
        frame.render_widget(
            Paragraph::new(" Session preview ")
                .style(Style::default().fg(Color::White).bg(Color::DarkGray)),
            header,
        );
        frame.render_widget(
            Paragraph::new(self.body.as_str())
                .wrap(Wrap { trim: false })
                .scroll((self.scroll.min(self.scroll_limit(area)), 0)),
            body,
        );
        frame.render_widget(
            Paragraph::new(" ↑/↓ PgUp/PgDn Home/End scroll · Esc/F3 back · Ctrl+Q quit ")
                .style(Style::default().fg(Color::DarkGray)),
            footer,
        );
    }
}

#[derive(Clone)]
struct IndexPicker {
    query: String,
    selected: usize,
    preview: Option<PreviewPage>,
}

impl IndexPicker {
    fn new(catalog: PickerCatalog<'_>) -> Self {
        Self {
            query: String::new(),
            selected: catalog.initial_selection(),
            preview: None,
        }
    }

    fn set_preview(
        &mut self,
        catalog: PickerCatalog<'_>,
        index: usize,
        result: Result<Option<SessionResumePreview>, String>,
    ) {
        self.preview = Some(PreviewPage {
            body: Arc::new(catalog.preview_body(index, result)),
            scroll: 0,
        });
    }

    fn preview_key(&mut self, key: KeyEvent, area: Rect) -> Option<IndexPickerAction> {
        let preview = self.preview.as_mut()?;
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return Some(IndexPickerAction::Continue);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('q') {
            return Some(IndexPickerAction::Cancel);
        }
        if matches!(key.code, KeyCode::Esc | KeyCode::F(3))
            || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c'))
        {
            self.preview = None;
            return Some(IndexPickerAction::Continue);
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return Some(IndexPickerAction::Continue);
        }
        let limit = preview.scroll_limit(area);
        let page = PreviewPage::body_area(area).height.max(1);
        preview.scroll = preview.scroll.min(limit);
        match key.code {
            KeyCode::Up => preview.scroll = preview.scroll.saturating_sub(1),
            KeyCode::Down => preview.scroll = preview.scroll.saturating_add(1).min(limit),
            KeyCode::PageUp => preview.scroll = preview.scroll.saturating_sub(page),
            KeyCode::PageDown => preview.scroll = preview.scroll.saturating_add(page).min(limit),
            KeyCode::Home => preview.scroll = 0,
            KeyCode::End => preview.scroll = limit,
            _ => {}
        }
        Some(IndexPickerAction::Continue)
    }

    fn key(
        &mut self,
        key: KeyEvent,
        page_size: usize,
        catalog: PickerCatalog<'_>,
    ) -> IndexPickerAction {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return IndexPickerAction::Continue;
        }

        let matches = catalog.filtered_indices(&self.query);
        self.selected = self.selected.min(matches.len().saturating_sub(1));

        if key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
            || (key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            if key.code == KeyCode::Esc && !self.query.is_empty() {
                self.query.clear();
                let all_matches = catalog.filtered_indices("");
                self.selected = preserve_selection(&matches, self.selected, &all_matches);
                return IndexPickerAction::Continue;
            }
            return IndexPickerAction::Cancel;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return IndexPickerAction::Continue;
        }

        match key.code {
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                self.selected = self
                    .selected
                    .saturating_add(1)
                    .min(matches.len().saturating_sub(1));
            }
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = matches.len().saturating_sub(1),
            KeyCode::PageUp => {
                self.selected = self.selected.saturating_sub(page_size.max(1));
            }
            KeyCode::PageDown => {
                self.selected = self
                    .selected
                    .saturating_add(page_size.max(1))
                    .min(matches.len().saturating_sub(1));
            }
            KeyCode::Backspace => {
                if pop_last_grapheme(&mut self.query) {
                    self.selected = preserve_selection(
                        &matches,
                        self.selected,
                        &catalog.filtered_indices(&self.query),
                    );
                }
            }
            KeyCode::Enter => {
                if let Some(index) = matches.get(self.selected) {
                    return IndexPickerAction::Select(*index);
                }
            }
            KeyCode::F(3) => {
                if let Some(index) = matches.get(self.selected) {
                    return IndexPickerAction::Preview(*index);
                }
            }
            KeyCode::Char(character) if !character.is_control() => {
                self.query.push(character);
                let next_matches = catalog.filtered_indices(&self.query);
                self.selected = preserve_selection(&matches, self.selected, &next_matches);
            }
            _ => {}
        }
        IndexPickerAction::Continue
    }

    fn paste(&mut self, text: &str, catalog: PickerCatalog<'_>) {
        if self.preview.is_some() {
            return;
        }
        let matches = catalog.filtered_indices(&self.query);
        let before = self.query.len();
        self.query
            .extend(text.chars().filter(|character| !character.is_control()));
        if self.query.len() != before {
            let next_matches = catalog.filtered_indices(&self.query);
            self.selected = preserve_selection(&matches, self.selected, &next_matches);
        }
    }

    fn render(&self, frame: &mut Frame<'_>, catalog: PickerCatalog<'_>) {
        if let Some(preview) = &self.preview {
            preview.render(frame);
            return;
        }
        let matches = catalog.filtered_indices(&self.query);
        let selected = self.selected.min(matches.len().saturating_sub(1));
        render_picker(frame, catalog, &matches, selected, &self.query);
    }
}

pub(crate) fn dispatch_catalog_action(
    picker: &SessionPicker,
    controller: &mut SessionCatalogController,
    action: PickerAction,
) -> PickerAction {
    match action {
        PickerAction::Browse(position) => {
            controller.page(picker.query().to_owned(), position);
            PickerAction::Continue
        }
        PickerAction::Preview(index, session_id) => {
            controller.preview(index, session_id);
            PickerAction::Continue
        }
        PickerAction::CancelPending => {
            controller.cancel_pending();
            PickerAction::Continue
        }
        action => action,
    }
}

pub fn select_session(
    database_path: &Path,
    configured_session_id: &SessionId,
) -> io::Result<Option<SessionId>> {
    let mut controller =
        SessionCatalogController::open(database_path, configured_session_id.clone())?;
    let mut picker = SessionPicker::paged(configured_session_id.clone());
    let mut terminal = match ratatui::try_init() {
        Ok(terminal) => terminal,
        Err(error) => return finish_picker(Err(error), ratatui::try_restore()),
    };
    let restore = TerminalRestore::new();
    let result = run_paged_picker(&mut terminal, &mut picker, &mut controller);
    let restored = restore.restore();
    finish_picker(result, restored)
}

/// Browse the fixed snapshots of the discovered projects without loading their
/// complete catalogs. Source indices refer to the caller's original array.
pub fn select_project_session_paged(
    sources: &[ProjectCatalogSource],
    issues: &[String],
) -> io::Result<ProjectPickerResult> {
    if sources.is_empty() {
        return Ok(ProjectPickerResult::Empty {
            issues: issues.to_vec(),
        });
    }
    let mut controller =
        SessionCatalogController::open_projects(sources.to_vec(), issues.to_vec())?;
    let mut picker = ProjectPagedPicker::new(issues.to_vec());
    let mut terminal = match ratatui::try_init() {
        Ok(terminal) => terminal,
        Err(error) => return finish_picker(Err(error), ratatui::try_restore()),
    };
    let restore = TerminalRestore::new();
    let result = run_project_paged_picker(&mut terminal, &mut picker, &mut controller);
    let restored = restore.restore();
    finish_picker(result, restored)
}

#[derive(Debug, PartialEq, Eq)]
enum ProjectAction {
    Continue,
    Cancel,
    Select(ProjectSessionKey),
    Preview(usize, ProjectSessionKey),
    Browse(ProjectPosition),
    CancelPending,
}

struct ProjectPagedPicker {
    entries: Vec<ProjectSessionEntry>,
    keys: Vec<ProjectSessionKey>,
    selection: IndexPicker,
    loading: bool,
    loading_selection: Option<ProjectSessionKey>,
    preview_pending: bool,
    has_previous: bool,
    has_next: bool,
    error: Option<String>,
    issues: Vec<String>,
    initial: bool,
}

impl ProjectPagedPicker {
    fn new(issues: Vec<String>) -> Self {
        Self {
            entries: Vec::new(),
            keys: Vec::new(),
            selection: IndexPicker::new(PickerCatalog::Projects(&[])),
            loading: true,
            loading_selection: None,
            preview_pending: false,
            has_previous: false,
            has_next: false,
            error: None,
            issues,
            initial: true,
        }
    }

    fn selected_key(&self) -> Option<ProjectSessionKey> {
        if self.loading || self.error.is_some() {
            self.loading_selection.clone()
        } else {
            self.keys.get(self.selection.selected).cloned()
        }
    }

    fn begin_search(&mut self, preferred: Option<ProjectSessionKey>) {
        self.loading = true;
        self.loading_selection = preferred;
        self.preview_pending = false;
        self.error = None;
        self.entries.clear();
        self.keys.clear();
        self.selection.selected = 0;
    }

    fn complete(&mut self, completion: CatalogCompletion) -> Option<ProjectPickerResult> {
        match completion {
            CatalogCompletion::ProjectPage(result) => match result {
                Ok(ProjectPage {
                    entries,
                    selected,
                    has_previous,
                    has_next,
                    issues,
                }) => {
                    self.keys.clear();
                    self.entries.clear();
                    for row in entries {
                        self.keys.push(row.key);
                        self.entries
                            .push(ProjectSessionEntry::new(row.workspace_root, row.session));
                    }
                    self.selection.selected = selected;
                    self.loading = false;
                    self.loading_selection = None;
                    self.has_previous = has_previous;
                    self.has_next = has_next;
                    self.error = None;
                    self.issues = issues;
                    if self.initial && self.selection.query.is_empty() && self.entries.is_empty() {
                        self.initial = false;
                        return Some(ProjectPickerResult::Empty {
                            issues: self.issues.clone(),
                        });
                    }
                    self.initial = false;
                }
                Err(error) => {
                    self.loading = false;
                    self.error = Some(error);
                    self.initial = false;
                }
            },
            CatalogCompletion::ProjectPreview { index, result } => {
                self.preview_pending = false;
                self.selection
                    .set_preview(PickerCatalog::Projects(&self.entries), index, result);
            }
            CatalogCompletion::Page(_) | CatalogCompletion::Preview { .. } => {
                unreachable!("project catalog completion")
            }
        }
        None
    }

    fn key(&mut self, key: KeyEvent, area: Rect) -> ProjectAction {
        if let Some(action) = self.selection.preview_key(key, area) {
            return if action == IndexPickerAction::Cancel {
                ProjectAction::Cancel
            } else {
                ProjectAction::Continue
            };
        }
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return ProjectAction::Continue;
        }
        if self.preview_pending {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('q') {
                return ProjectAction::Cancel;
            }
            if matches!(key.code, KeyCode::Esc | KeyCode::F(3))
                || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c'))
            {
                self.preview_pending = false;
                return ProjectAction::CancelPending;
            }
            return ProjectAction::Continue;
        }
        if key.code == KeyCode::Esc
            || (key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('c' | 'q')))
        {
            if key.code == KeyCode::Esc && !self.selection.query.is_empty() {
                let preferred = self.selected_key();
                self.selection.query.clear();
                self.begin_search(preferred.clone());
                return ProjectAction::Browse(ProjectPosition::First { preferred });
            }
            return ProjectAction::Cancel;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return ProjectAction::Continue;
        }
        if key.code == KeyCode::Backspace {
            let preferred = self.selected_key();
            if pop_last_grapheme(&mut self.selection.query) {
                self.begin_search(preferred.clone());
                return ProjectAction::Browse(ProjectPosition::First { preferred });
            }
            return ProjectAction::Continue;
        }
        if let KeyCode::Char(character) = key.code
            && !character.is_control()
        {
            let preferred = self.selected_key();
            self.selection.query.push(character);
            self.begin_search(preferred.clone());
            return ProjectAction::Browse(ProjectPosition::First { preferred });
        }
        if self.loading || self.error.is_some() {
            return ProjectAction::Continue;
        }
        let selected = self
            .selection
            .selected
            .min(self.keys.len().saturating_sub(1));
        if self.keys.is_empty() {
            return ProjectAction::Continue;
        }
        let amount = list_capacity(area.height.saturating_sub(3), PROJECT_ROW_HEIGHT).max(1);
        let position = match key.code {
            KeyCode::Up if selected > 0 => {
                self.selection.selected = selected - 1;
                None
            }
            KeyCode::PageUp if selected >= amount => {
                self.selection.selected = selected - amount;
                None
            }
            KeyCode::Up | KeyCode::PageUp if self.has_previous => {
                Some(ProjectPosition::Previous(self.keys[0].clone()))
            }
            KeyCode::Up | KeyCode::PageUp => {
                self.selection.selected = 0;
                None
            }
            KeyCode::Down if selected + 1 < self.keys.len() => {
                self.selection.selected = selected + 1;
                None
            }
            KeyCode::PageDown if selected + amount < self.keys.len() => {
                self.selection.selected = selected + amount;
                None
            }
            KeyCode::Down | KeyCode::PageDown if self.has_next => Some(ProjectPosition::Next(
                self.keys.last().expect("nonempty page").clone(),
            )),
            KeyCode::Down | KeyCode::PageDown => {
                self.selection.selected = self.keys.len() - 1;
                None
            }
            KeyCode::Home => Some(ProjectPosition::First { preferred: None }),
            KeyCode::End => Some(ProjectPosition::Last),
            KeyCode::Enter => return ProjectAction::Select(self.keys[selected].clone()),
            KeyCode::F(3) => {
                self.preview_pending = true;
                return ProjectAction::Preview(selected, self.keys[selected].clone());
            }
            _ => None,
        };
        if let Some(position) = position {
            self.begin_search(self.selected_key());
            ProjectAction::Browse(position)
        } else {
            ProjectAction::Continue
        }
    }

    fn paste(&mut self, text: &str) -> ProjectAction {
        if self.selection.preview.is_some() || self.preview_pending {
            return ProjectAction::Continue;
        }
        let preferred = self.selected_key();
        let before = self.selection.query.len();
        self.selection
            .query
            .extend(text.chars().filter(|character| !character.is_control()));
        if self.selection.query.len() == before {
            return ProjectAction::Continue;
        }
        self.begin_search(preferred.clone());
        ProjectAction::Browse(ProjectPosition::First { preferred })
    }

    fn render(&self, frame: &mut Frame<'_>) {
        if let Some(preview) = &self.selection.preview {
            preview.render(frame);
            return;
        }
        let matches = (0..self.entries.len()).collect::<Vec<_>>();
        render_picker_with_issues(
            frame,
            PickerCatalog::Projects(&self.entries),
            &matches,
            self.selection.selected,
            &self.selection.query,
            &self.issues,
        );
        let area = frame.area();
        let header = Rect::new(area.x, area.y, area.width, u16::from(area.height > 0));
        let status = if self.loading {
            "Searching…".to_owned()
        } else if self.preview_pending {
            "Loading preview…".to_owned()
        } else if self.error.is_some() {
            "Could not read Sessions".to_owned()
        } else {
            format!(
                "{} on page{}{}",
                self.entries.len(),
                if self.has_previous {
                    " · earlier ↑"
                } else {
                    ""
                },
                if self.has_next { " · more ↓" } else { "" }
            )
        };
        frame.render_widget(Clear, header);
        frame.render_widget(
            Paragraph::new(format!(" CodePursuit  Resume across projects · {status} "))
                .style(Style::default().fg(Color::White).bg(Color::DarkGray)),
            header,
        );
        if self.loading || self.preview_pending || self.error.is_some() {
            let issue_height = if self.issues.is_empty() { 0 } else { 2 };
            let list = Rect::new(
                area.x,
                area.y.saturating_add(2).min(area.bottom()),
                area.width,
                area.height.saturating_sub(3 + issue_height),
            );
            frame.render_widget(Clear, list);
            let message = self
                .error
                .as_ref()
                .map(|error| format!(" Could not read Sessions: {}", terminal_text(error)))
                .unwrap_or_else(|| {
                    if self.preview_pending {
                        " Loading preview…".to_owned()
                    } else {
                        " Searching Sessions…".to_owned()
                    }
                });
            frame.render_widget(Paragraph::new(message).wrap(Wrap { trim: false }), list);
        }
    }
}

fn dispatch_project_action(
    picker: &ProjectPagedPicker,
    controller: &mut SessionCatalogController,
    action: ProjectAction,
) -> ProjectAction {
    match action {
        ProjectAction::Browse(position) => {
            controller.project_page(picker.selection.query.clone(), position);
            ProjectAction::Continue
        }
        ProjectAction::Preview(index, key) => {
            controller.project_preview(index, key);
            ProjectAction::Continue
        }
        ProjectAction::CancelPending => {
            controller.cancel_pending();
            ProjectAction::Continue
        }
        action => action,
    }
}

fn run_project_paged_picker<B: Backend>(
    terminal: &mut Terminal<B>,
    picker: &mut ProjectPagedPicker,
    controller: &mut SessionCatalogController,
) -> io::Result<ProjectPickerResult> {
    loop {
        if let Some(completion) = controller.take_completed()
            && let Some(result) = picker.complete(completion)
        {
            return Ok(result);
        }
        terminal
            .draw(|frame| picker.render(frame))
            .map_err(|error| io::Error::other(error.to_string()))?;
        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        let action = match event::read()? {
            Event::Key(key) => {
                let area = terminal
                    .size()
                    .map_err(|error| io::Error::other(error.to_string()))?;
                picker.key(key, Rect::new(0, 0, area.width, area.height))
            }
            Event::Paste(text) => picker.paste(&text),
            _ => ProjectAction::Continue,
        };
        match dispatch_project_action(picker, controller, action) {
            ProjectAction::Continue => {}
            ProjectAction::Cancel => return Ok(ProjectPickerResult::Cancelled),
            ProjectAction::Select(key) => return Ok(ProjectPickerResult::Selected(key)),
            ProjectAction::Browse(_)
            | ProjectAction::Preview(..)
            | ProjectAction::CancelPending => unreachable!("project picker action"),
        }
    }
}

fn run_paged_picker<B: Backend>(
    terminal: &mut Terminal<B>,
    picker: &mut SessionPicker,
    controller: &mut SessionCatalogController,
) -> io::Result<Option<SessionId>> {
    loop {
        if let Some(completion) = controller.take_completed() {
            picker.complete(completion);
        }
        terminal
            .draw(|frame| picker.render(frame))
            .map_err(|error| io::Error::other(error.to_string()))?;
        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        let action = match event::read()? {
            Event::Key(key) => {
                let area = terminal
                    .size()
                    .map_err(|error| io::Error::other(error.to_string()))?;
                picker.key(key, Rect::new(0, 0, area.width, area.height))
            }
            Event::Paste(text) => picker.paste(&text),
            _ => PickerAction::Continue,
        };
        match dispatch_catalog_action(picker, controller, action) {
            PickerAction::Continue => {}
            PickerAction::Cancel => return Ok(None),
            PickerAction::Select(session_id) => return Ok(Some(session_id)),
            PickerAction::AllProjects
            | PickerAction::Browse(_)
            | PickerAction::Preview(..)
            | PickerAction::CancelPending => unreachable!("standalone picker action"),
        }
    }
}

fn render_picker(
    frame: &mut Frame<'_>,
    catalog: PickerCatalog<'_>,
    matches: &[usize],
    selected: usize,
    query: &str,
) {
    render_picker_with_issues(frame, catalog, matches, selected, query, &[]);
}

fn render_picker_with_issues(
    frame: &mut Frame<'_>,
    catalog: PickerCatalog<'_>,
    matches: &[usize],
    selected: usize,
    query: &str,
    issues: &[String],
) {
    let issue_height = if issues.is_empty() { 0 } else { 2 };
    let [header, filter, list, issue_area, footer] = frame.area().layout(&Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(issue_height),
        Constraint::Length(1),
    ]));
    if !issues.is_empty() {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(format!(
                    " Discovery incomplete ({}): {}",
                    issues.len(),
                    issues[0]
                )),
                Line::from(" Run `codepursuit sessions list --all` for all discovery issues."),
            ])
            .style(Style::default().fg(Color::Yellow)),
            issue_area,
        );
    }
    frame.render_widget(
        Paragraph::new(format!(
            " CodePursuit  {}  {}/{} {} ",
            match catalog {
                PickerCatalog::Sessions(_, _) => "Resume session",
                PickerCatalog::Projects(_) => "Resume across projects",
            },
            if matches.is_empty() { 0 } else { selected + 1 },
            matches.len(),
            if query.is_empty() {
                "sessions"
            } else {
                "matches"
            },
        ))
        .style(Style::default().fg(Color::White).bg(Color::DarkGray)),
        header,
    );
    let suffix = query_suffix(query, usize::from(filter.width.saturating_sub(2)));
    let input = if query.is_empty() {
        match catalog {
            PickerCatalog::Sessions(_, _) => {
                " Search tasks, models, IDs or has:draft · combine words"
            }
            PickerCatalog::Projects(_) => {
                " Search roots, tasks, models, IDs or has:draft · combine words"
            }
        }
        .to_owned()
    } else {
        format!(
            "{}{suffix}",
            if suffix.len() < query.len() {
                "…"
            } else {
                " "
            }
        )
    };
    frame.render_widget(
        Paragraph::new(input).style(Style::default().fg(Color::Cyan)),
        filter,
    );
    if filter.width > 0 && filter.height > 0 {
        let cursor = (1 + suffix.width() as u16).min(filter.width - 1);
        frame.set_cursor_position((filter.x + cursor, filter.y));
    }
    match catalog {
        PickerCatalog::Sessions(sessions, current) => {
            render_sessions(frame, list, sessions, current, matches, selected, query);
        }
        PickerCatalog::Projects(entries) => {
            render_project_sessions(frame, list, entries, matches, selected, query);
        }
    }
    frame.render_widget(
        Paragraph::new(if query.is_empty() {
            " Type to filter · ↑/↓ move · F3 preview · Enter resume · Esc/Ctrl+C cancel "
        } else {
            " Type to filter · Backspace erase · F3 preview · Esc clear · Enter resume "
        })
        .style(Style::default().fg(Color::DarkGray)),
        footer,
    );
}

fn query_suffix(query: &str, width: usize) -> &str {
    let mut start = query.len();
    let mut used = 0;
    for (index, grapheme) in query.grapheme_indices(true).rev() {
        if used + grapheme.width() > width {
            break;
        }
        used += grapheme.width();
        start = index;
    }
    &query[start..]
}

fn render_sessions(
    frame: &mut Frame<'_>,
    area: Rect,
    sessions: &[SessionCatalogEntry],
    current_session_id: &SessionId,
    matches: &[usize],
    selected: usize,
    query: &str,
) {
    if matches.is_empty() {
        frame.render_widget(
            Paragraph::new(if query.is_empty() {
                " No Sessions are available."
            } else {
                " No Sessions match the current filter."
            })
            .style(Style::default().fg(Color::Gray)),
            area,
        );
        return;
    }

    let capacity = picker_list_capacity(area.height);
    let visible = visible_window(selected, matches.len(), capacity);
    let mut lines = Vec::with_capacity(visible.len() * ROW_HEIGHT as usize);
    let now = now_milliseconds();

    for index in visible {
        let session = &sessions[matches[index]];
        let is_selected = index == selected;
        let (row_style, marker_style) = picker_row_styles(is_selected);
        lines.push(session_title_line(
            session,
            is_selected,
            row_style,
            marker_style,
        ));

        let current = if session.session_id() == current_session_id {
            "yes"
        } else {
            "no"
        };
        let parent = session_parent_label(session);
        lines.push(
            Line::from(format!(
                "     {} · current {current}{parent}",
                single_line_terminal_text(session.session_id().as_str()),
            ))
            .style(row_style.fg(Color::Gray)),
        );
        lines.push(
            Line::from(format!("     {}", session_model_activity(session, now)))
                .style(row_style.fg(Color::Gray)),
        );
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn render_project_sessions(
    frame: &mut Frame<'_>,
    area: Rect,
    entries: &[ProjectSessionEntry],
    matches: &[usize],
    selected: usize,
    query: &str,
) {
    if matches.is_empty() {
        frame.render_widget(
            Paragraph::new(if query.is_empty() {
                " No Sessions are available."
            } else {
                " No Sessions match the current filter."
            })
            .style(Style::default().fg(Color::Gray)),
            area,
        );
        return;
    }

    let capacity = list_capacity(area.height, PROJECT_ROW_HEIGHT);
    let visible = visible_window(selected, matches.len(), capacity);
    let mut lines = Vec::with_capacity(visible.len() * PROJECT_ROW_HEIGHT as usize);
    let now = now_milliseconds();

    for index in visible {
        let entry = &entries[matches[index]];
        let is_selected = index == selected;
        let (row_style, marker_style) = picker_row_styles(is_selected);
        lines.push(session_title_line(
            &entry.session,
            is_selected,
            row_style,
            marker_style,
        ));
        lines.push(
            Line::from(project_workspace_line(entry, usize::from(area.width)))
                .style(row_style.fg(Color::Gray)),
        );
        lines.push(
            Line::from(project_session_metadata(entry, now)).style(row_style.fg(Color::Gray)),
        );
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn picker_row_styles(is_selected: bool) -> (Style, Style) {
    let row_style = if is_selected {
        Style::default().bg(Color::DarkGray)
    } else {
        Style::default()
    };
    let marker_style = if is_selected {
        Style::default()
            .fg(Color::Cyan)
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    (row_style, marker_style)
}

fn session_title_line(
    session: &SessionCatalogEntry,
    is_selected: bool,
    row_style: Style,
    marker_style: Style,
) -> Line<'static> {
    Line::from(vec![
        Span::styled(if is_selected { " › " } else { "   " }, marker_style),
        Span::styled(
            session_description(session),
            row_style.fg(Color::White).add_modifier(Modifier::BOLD),
        ),
    ])
    .style(row_style)
}

fn session_parent_label(session: &SessionCatalogEntry) -> String {
    session.lineage().map_or_else(String::new, |lineage| {
        format!(
            " · parent {}@{}",
            single_line_terminal_text(lineage.parent_session_id().as_str()),
            single_line_terminal_text(lineage.parent_checkpoint_id().as_str())
        )
    })
}

fn project_workspace_line(entry: &ProjectSessionEntry, width: usize) -> String {
    let root = single_line_terminal_text(&entry.workspace_root.to_string_lossy());
    let available = width.saturating_sub(5);
    if root.width() <= available {
        format!("     {root}")
    } else {
        let suffix = query_suffix(&root, available.saturating_sub(1));
        format!("     …{suffix}")
    }
}

fn session_model_activity(session: &SessionCatalogEntry, now: Option<i64>) -> String {
    let model = session
        .model()
        .map_or_else(|| "(model unknown)".to_owned(), single_line_terminal_text);
    let mut status = session_status(session);
    if !status.is_empty() {
        status.push_str(" · ");
    }
    format!(
        "{status}{model} · last activity {}",
        activity_label(session.last_activity_milliseconds(), now),
    )
}

fn project_session_metadata(entry: &ProjectSessionEntry, now: Option<i64>) -> String {
    let session = &entry.session;
    format!(
        "     {} · {}{}",
        session_model_activity(session, now),
        single_line_terminal_text(session.session_id().as_str()),
        session_parent_label(session),
    )
}

fn now_milliseconds() -> Option<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
}

fn activity_label(activity: Option<i64>, now: Option<i64>) -> String {
    let Some(activity) = activity else {
        return "unknown".to_owned();
    };
    let Some(now) = now else {
        return format!("{activity} ms Unix");
    };
    let elapsed = i128::from(now) - i128::from(activity);
    if elapsed < 0 {
        return format!("in {} (future timestamp)", activity_duration(-elapsed));
    }
    if elapsed < 60_000 {
        "just now".to_owned()
    } else {
        format!("{} ago", activity_duration(elapsed))
    }
}

fn activity_duration(milliseconds: i128) -> String {
    if milliseconds < 60_000 {
        "<1m".to_owned()
    } else if milliseconds < 3_600_000 {
        format!("{}m", milliseconds / 60_000)
    } else if milliseconds < 86_400_000 {
        format!("{}h", milliseconds / 3_600_000)
    } else {
        format!("{}d", milliseconds / 86_400_000)
    }
}

pub(crate) fn picker_list_capacity(height: u16) -> usize {
    list_capacity(height, ROW_HEIGHT)
}

fn list_capacity(height: u16, row_height: u16) -> usize {
    (height / row_height).max(1) as usize
}

fn filtered_session_indices(sessions: &[SessionCatalogEntry], query: &str) -> Vec<usize> {
    let mut matches = filtered_indices(sessions, query, catalog_session_matches);
    matches.sort_by(|&left, &right| {
        sessions[right]
            .last_activity_milliseconds()
            .cmp(&sessions[left].last_activity_milliseconds())
            .then_with(|| {
                sessions[left]
                    .session_id()
                    .as_str()
                    .cmp(sessions[right].session_id().as_str())
            })
    });
    matches
}

fn filtered_project_session_indices(entries: &[ProjectSessionEntry], query: &str) -> Vec<usize> {
    filtered_indices(entries, query, |entry, query| {
        project_session_matches(&entry.session, &entry.workspace_root, query)
    })
}

fn filtered_indices<T>(
    entries: &[T],
    query: &str,
    mut matches: impl FnMut(&T, &str) -> bool,
) -> Vec<usize> {
    let query = query.to_lowercase();
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| matches(entry, &query).then_some(index))
        .collect()
}

pub(crate) fn project_session_matches(
    session: &SessionCatalogEntry,
    root: &Path,
    query: &str,
) -> bool {
    let root = root.to_string_lossy().to_lowercase();
    query
        .split_whitespace()
        .all(|term| session_term_matches(session, Some(&root), term))
}

pub(crate) fn catalog_session_matches(session: &SessionCatalogEntry, query: &str) -> bool {
    query
        .split_whitespace()
        .all(|term| session_term_matches(session, None, term))
}

fn session_term_matches(session: &SessionCatalogEntry, root: Option<&str>, query: &str) -> bool {
    if query == "has:draft" {
        return session.has_draft();
    }
    root.is_some_and(|path| path.contains(query))
        || session_matches(
            session.session_id().as_str(),
            &session_description(session),
            session.lineage().map(|lineage| {
                (
                    lineage.parent_session_id().as_str(),
                    lineage.parent_checkpoint_id().as_str(),
                )
            }),
            query,
        )
        || session
            .model()
            .is_some_and(|model| model.to_lowercase().contains(query))
        || session_status(session).to_lowercase().contains(query)
        || session
            .first_input_preview()
            .is_some_and(|text| text.to_lowercase().contains(query))
}

fn session_matches(
    session_id: &str,
    description: &str,
    lineage: Option<(&str, &str)>,
    query: &str,
) -> bool {
    query.is_empty()
        || session_id.to_lowercase().contains(query)
        || description.to_lowercase().contains(query)
        || lineage.is_some_and(|(parent_session_id, parent_checkpoint_id)| {
            parent_session_id.to_lowercase().contains(query)
                || parent_checkpoint_id.to_lowercase().contains(query)
        })
}

fn preserve_selection(old_matches: &[usize], selected: usize, new_matches: &[usize]) -> usize {
    let Some(old_index) = old_matches.get(selected) else {
        return 0;
    };
    new_matches
        .iter()
        .position(|index| index == old_index)
        .unwrap_or(0)
}

fn pop_last_grapheme(input: &mut String) -> bool {
    let Some((index, _)) = input.grapheme_indices(true).next_back() else {
        return false;
    };
    input.truncate(index);
    true
}

fn visible_window(selected: usize, len: usize, capacity: usize) -> Range<usize> {
    let capacity = capacity.min(len);
    let start = selected
        .saturating_sub(capacity.saturating_sub(1))
        .min(len - capacity);
    start..start + capacity
}

fn finish_picker<T>(result: io::Result<T>, restored: io::Result<()>) -> io::Result<T> {
    match (result, restored) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(restore_error)) => Err(io::Error::other(format!(
            "session picker failed: {error}; terminal restore failed: {restore_error}"
        ))),
    }
}

struct TerminalRestore {
    active: bool,
}

impl TerminalRestore {
    fn new() -> Self {
        Self { active: true }
    }

    fn restore(mut self) -> io::Result<()> {
        self.active = false;
        ratatui::try_restore()
    }
}

impl Drop for TerminalRestore {
    fn drop(&mut self) {
        if self.active {
            let _ = ratatui::try_restore();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_core::{
        AccountProfileIdentity, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind,
        ProviderModelIdentity, ProviderTargetV1, ProviderTransportOptionsFingerprint,
        ReducerAction, ReducerCommand, SemanticLedgerEntry, TurnInputSource, reduce,
    };
    use codepursuit_protocol::{CommandId, TurnId};
    use codepursuit_storage::{SessionDescriptor, SqliteRuntimeJournal};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn test_catalog(session_id: &SessionId) -> (std::path::PathBuf, Vec<SessionCatalogEntry>) {
        static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-session-picker-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("runtime.db");
        let journal = SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap();
        drop(journal);
        let sessions = SqliteRuntimeJournal::list_sessions(&path).unwrap();
        (directory, sessions)
    }

    fn test_project_entry(
        workspace_root: &str,
        session_id: &SessionId,
        model: &str,
        input: &str,
    ) -> (PathBuf, ProjectSessionEntry) {
        let (directory, _) = test_catalog(session_id);
        let path = directory.join("runtime.db");
        let mut journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
        let descriptor = test_descriptor(model);
        journal.bind_session_descriptor(&descriptor).unwrap();
        append_test_input(&mut journal, input);
        drop(journal);
        let session = SqliteRuntimeJournal::list_sessions(&path)
            .unwrap()
            .pop()
            .unwrap();
        (
            directory,
            ProjectSessionEntry::new(PathBuf::from(workspace_root), session),
        )
    }

    fn test_descriptor(model: &str) -> SessionDescriptor {
        SessionDescriptor::new(
            ProviderTargetV1::new(
                ProviderKind::new("fixture").unwrap(),
                ProviderEndpointV1::new("https://fixture.invalid", "/v1", "fixture-destination")
                    .unwrap(),
                AccountProfileIdentity::Anonymous,
                ProviderApiSurfaceV1::new("fixture", "current").unwrap(),
                ProviderModelIdentity::new(model).unwrap(),
                ProviderTransportOptionsFingerprint::new("fixture-options").unwrap(),
            ),
            "{}",
        )
        .unwrap()
    }

    fn append_test_input(journal: &mut SqliteRuntimeJournal, input: &str) {
        let turn_id = TurnId::new("picker-turn").unwrap();
        let revision = journal.projection().revision();
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision: revision,
                action: ReducerAction::StartTurn {
                    turn_id: turn_id.clone(),
                },
            },
        )
        .unwrap();
        journal
            .commit(
                CommandId::new("picker-input").unwrap(),
                revision,
                reduction,
                vec![SemanticLedgerEntry::UserInputAccepted {
                    turn_id,
                    source: TurnInputSource::User,
                    input: input.to_owned(),
                    attachments: Vec::new(),
                }],
            )
            .unwrap();
    }

    fn test_catalog_with_activity() -> (tempfile::TempDir, Vec<SessionCatalogEntry>) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runtime.db");
        let fixtures = [
            (
                "a-tie",
                Some("Model-A"),
                Some(2_000_i64),
                Some("Shared task"),
            ),
            ("b-unknown", None, None, None),
            ("m-old", Some("Model-Old"), Some(1_000), None),
            ("z-tie", Some("Model-B"), Some(2_000), Some("Shared task")),
        ];
        for (index, (id, model, activity, name)) in fixtures.into_iter().enumerate() {
            let session_id = SessionId::new(id).unwrap();
            let mut journal = if index == 0 {
                SqliteRuntimeJournal::create(&path, session_id.clone()).unwrap()
            } else {
                SqliteRuntimeJournal::create_in_database(&path, session_id.clone()).unwrap()
            };
            if let Some(model) = model {
                journal
                    .bind_session_descriptor(&test_descriptor(model))
                    .unwrap();
            }
            if let Some(name) = name {
                journal.set_session_name(Some(name)).unwrap();
            }
            if activity.is_some() {
                append_test_input(&mut journal, "Original request");
            }
            drop(journal);
            if let Some(activity) = activity {
                let connection = rusqlite::Connection::open(&path).unwrap();
                connection
                    .execute(
                        "UPDATE execution_events SET timestamp_milliseconds = ?1 WHERE session_id = ?2",
                        rusqlite::params![activity, session_id.as_str()],
                    )
                    .unwrap();
            }
        }
        let sessions = SqliteRuntimeJournal::list_sessions(&path).unwrap();
        (directory, sessions)
    }

    #[test]
    fn project_pages_keep_source_identity_order_and_snapshot_preview() {
        let directory = tempfile::tempdir().unwrap();
        let mut sources = Vec::new();
        for root in ["z-workspace", "a-İSTANBUL"] {
            let workspace = directory.path().join(root);
            std::fs::create_dir(&workspace).unwrap();
            let database = workspace.join("sessions.db");
            for index in 0..140 {
                let id = SessionId::new(format!("item-{index:03}")).unwrap();
                let mut journal = if index == 0 {
                    SqliteRuntimeJournal::create(&database, id).unwrap()
                } else {
                    SqliteRuntimeJournal::create_in_database(&database, id).unwrap()
                };
                if index < 80 {
                    append_test_input(&mut journal, &format!("first request from {root}"));
                }
                if root == "z-workspace" && index == 139 {
                    journal.set_session_name(Some("İSTANBUL needle")).unwrap();
                }
            }
            let connection = rusqlite::Connection::open(&database).unwrap();
            connection
                .execute(
                    "UPDATE execution_events SET timestamp_milliseconds = CASE WHEN session_id < 'item-040' THEN 2000 ELSE -10 END",
                    [],
                )
                .unwrap();
            drop(connection);
            sources.push(ProjectCatalogSource {
                database_path: database,
                workspace_root: workspace.clone(),
                config_path: workspace.join("config.json"),
            });
        }
        let good_second = sources.pop().unwrap();
        let second_database = good_second.database_path.clone();
        let bad_directory = directory.path().join("not-a-file");
        std::fs::create_dir(&bad_directory).unwrap();
        sources.push(ProjectCatalogSource {
            database_path: bad_directory,
            workspace_root: directory.path().join("bad-root"),
            config_path: directory.path().join("bad-config.json"),
        });
        sources.push(good_second);
        let corrupt = directory.path().join("corrupt.db");
        std::fs::write(&corrupt, b"not a database").unwrap();
        sources.push(ProjectCatalogSource {
            database_path: corrupt,
            workspace_root: directory.path().join("corrupt-root"),
            config_path: directory.path().join("corrupt-config.json"),
        });
        let missing = directory.path().join("missing.db");
        sources.push(ProjectCatalogSource {
            database_path: missing.clone(),
            workspace_root: directory.path().join("missing-root"),
            config_path: directory.path().join("missing-config.json"),
        });
        let mut controller =
            SessionCatalogController::open_projects(sources, vec!["discovery issue".into()])
                .unwrap();
        let mut expected = Vec::new();
        for range in [0..40, 40..80, 80..140] {
            for source_index in [2, 0] {
                for index in range.clone() {
                    expected.push(ProjectSessionKey {
                        source_index,
                        session_id: SessionId::new(format!("item-{index:03}")).unwrap(),
                    });
                }
            }
        }
        let mut forward = Vec::new();
        loop {
            let CatalogCompletion::ProjectPage(Ok(page)) = controller.wait_for_completion() else {
                panic!("expected project page")
            };
            assert!(page.entries.len() <= 32);
            assert_eq!(page.issues.len(), 3);
            assert!(
                page.issues
                    .iter()
                    .any(|issue| issue.contains("bad-config.json")
                        && issue.contains("not a regular file"))
            );
            assert!(
                page.issues
                    .iter()
                    .any(|issue| issue.contains("corrupt-config.json"))
            );
            forward.extend(page.entries.iter().map(|row| row.key.clone()));
            if !page.has_next {
                break;
            }
            controller.project_page(
                String::new(),
                ProjectPosition::Next(page.entries.last().unwrap().key.clone()),
            );
        }
        assert_eq!(forward, expected);
        assert!(!missing.exists());
        let connection = rusqlite::Connection::open(&second_database).unwrap();
        let changed = connection.execute(
            "UPDATE semantic_ledger SET payload_json = replace(payload_json, ?1, ?2) WHERE session_id = ?3",
            rusqlite::params!["first request from a-İSTANBUL", "changed after snapshot", "item-000"],
        ).unwrap();
        assert_eq!(changed, 1);
        drop(connection);

        controller.project_page(String::new(), ProjectPosition::Last);
        let mut backward = Vec::new();
        loop {
            let CatalogCompletion::ProjectPage(Ok(page)) = controller.wait_for_completion() else {
                panic!("expected reverse project page")
            };
            backward.extend(page.entries.iter().rev().map(|row| row.key.clone()));
            if !page.has_previous {
                break;
            }
            controller.project_page(
                String::new(),
                ProjectPosition::Previous(page.entries.first().unwrap().key.clone()),
            );
        }
        assert_eq!(backward, expected.iter().rev().cloned().collect::<Vec<_>>());

        for (source_index, root) in [(0, "z-workspace"), (2, "a-İSTANBUL")] {
            controller.project_preview(
                0,
                ProjectSessionKey {
                    source_index,
                    session_id: SessionId::new("item-000").unwrap(),
                },
            );
            let CatalogCompletion::ProjectPreview {
                result: Ok(Some(preview)),
                ..
            } = controller.wait_for_completion()
            else {
                panic!("expected source preview")
            };
            assert_eq!(preview.first.text, format!("first request from {root}"));
        }
        controller.project_page("needle".into(), ProjectPosition::First { preferred: None });
        let CatalogCompletion::ProjectPage(Ok(page)) = controller.wait_for_completion() else {
            panic!("expected sparse project search")
        };
        assert_eq!(page.entries.len(), 1);
        assert_eq!(
            page.entries[0].key,
            ProjectSessionKey {
                source_index: 0,
                session_id: SessionId::new("item-139").unwrap()
            }
        );
        controller.project_page(
            "i\u{307}stanbul".into(),
            ProjectPosition::First { preferred: None },
        );
        let CatalogCompletion::ProjectPage(Ok(page)) = controller.wait_for_completion() else {
            panic!("expected Unicode workspace search")
        };
        assert_eq!(page.entries.len(), 32);
        assert!(page.entries.iter().all(|row| row.key.source_index == 2));
        assert!(page.has_next);
        drop(controller);
        assert_eq!(
            SqliteRuntimeJournal::first_request_preview(
                &second_database,
                SessionId::new("item-000").unwrap()
            )
            .unwrap()
            .unwrap()
            .text,
            "changed after snapshot"
        );
    }

    #[test]
    fn project_picker_keeps_selected_key_while_replacing_queries_and_preview() {
        let directory = tempfile::tempdir().unwrap();
        let mut sources = Vec::new();
        for root in ["alpha", "beta"] {
            let workspace = directory.path().join(root);
            std::fs::create_dir(&workspace).unwrap();
            let path = workspace.join("sessions.db");
            let id = SessionId::new("same-id").unwrap();
            let mut journal = SqliteRuntimeJournal::create(&path, id).unwrap();
            append_test_input(&mut journal, &format!("first request from {root}"));
            drop(journal);
            let connection = rusqlite::Connection::open(&path).unwrap();
            connection
                .execute(
                    "UPDATE execution_events SET timestamp_milliseconds = 10",
                    [],
                )
                .unwrap();
            drop(connection);
            sources.push(ProjectCatalogSource {
                database_path: path,
                workspace_root: workspace.clone(),
                config_path: workspace.join("config.json"),
            });
        }
        let mut controller = SessionCatalogController::open_projects(sources, Vec::new()).unwrap();
        let mut picker = ProjectPagedPicker::new(Vec::new());
        let area = Rect::new(0, 0, 100, 12);
        assert!(picker.complete(controller.wait_for_completion()).is_none());
        picker.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), area);
        let selected = ProjectSessionKey {
            source_index: 1,
            session_id: SessionId::new("same-id").unwrap(),
        };
        assert_eq!(picker.selected_key(), Some(selected.clone()));
        for character in ['f', 'i'] {
            let action = picker.key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                area,
            );
            dispatch_project_action(&picker, &mut controller, action);
            assert_eq!(
                picker.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), area),
                ProjectAction::Continue
            );
        }
        assert!(picker.complete(controller.wait_for_completion()).is_none());
        assert_eq!(picker.selected_key(), Some(selected.clone()));
        let action = picker.key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE), area);
        dispatch_project_action(&picker, &mut controller, action);
        assert!(picker.complete(controller.wait_for_completion()).is_none());
        assert!(
            picker
                .selection
                .preview
                .as_ref()
                .unwrap()
                .body
                .contains("first request from beta")
        );
        picker.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), area);
        assert_eq!(picker.selection.query, "fi");
        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), area),
            ProjectAction::Select(selected)
        );
    }

    #[test]
    fn project_picker_distinguishes_incomplete_empty_and_read_error() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing.db");
        let bad = directory.path().join("bad.db");
        std::fs::write(&bad, b"not a database").unwrap();
        let sources = [missing.clone(), bad]
            .into_iter()
            .enumerate()
            .map(|(index, database_path)| ProjectCatalogSource {
                database_path,
                workspace_root: directory.path().join(format!("root-{index}")),
                config_path: directory.path().join(format!("config-{index}")),
            })
            .collect();
        let mut controller = SessionCatalogController::open_projects(sources, Vec::new()).unwrap();
        let mut picker = ProjectPagedPicker::new(Vec::new());
        let result = picker.complete(controller.wait_for_completion());
        assert!(
            matches!(result, Some(ProjectPickerResult::Empty { issues }) if issues.len() == 1 && issues[0].contains("config-1"))
        );
        assert!(!missing.exists());

        let mut picker = ProjectPagedPicker::new(Vec::new());
        assert!(
            picker
                .complete(CatalogCompletion::ProjectPage(Err("read failed".into())))
                .is_none()
        );
        let area = Rect::new(0, 0, 80, 10);
        assert_eq!(picker.error.as_deref(), Some("read failed"));
        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), area),
            ProjectAction::Continue
        );
        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), area),
            ProjectAction::Cancel
        );
    }

    #[test]
    fn paged_picker_shows_previous_task_beside_empty_current_and_returns_from_preview() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runtime.db");
        let previous = SessionId::new("previous").unwrap();
        let current = SessionId::new("current").unwrap();
        let mut journal = SqliteRuntimeJournal::create(&path, previous.clone()).unwrap();
        journal
            .bind_session_descriptor(&test_descriptor("fixture-model"))
            .unwrap();
        append_test_input(&mut journal, "Repair checkout totals");
        drop(journal);
        drop(SqliteRuntimeJournal::create_in_database(&path, current.clone()).unwrap());

        let mut controller = SessionCatalogController::open(&path, current.clone()).unwrap();
        let mut picker = SessionPicker::paged(current.clone());
        picker.complete(controller.wait_for_completion());
        let area = Rect::new(0, 0, 102, 32);
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(area.width, area.height)).unwrap();
        let mut draw = |picker: &SessionPicker| {
            terminal.draw(|frame| picker.render(frame)).unwrap();
            let buffer = terminal.backend().buffer();
            (0..area.height)
                .map(|y| {
                    (0..area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let rows = draw(&picker);
        assert!(
            rows[2].contains("Repair checkout totals"),
            "\n{}",
            rows[..8].join("\n")
        );
        assert!(rows[3].contains("previous · current no"));
        assert!(rows[5].contains("› (no requests yet)"));
        assert!(rows[6].contains("current · current yes"));
        assert!(!rows[0].contains("earlier ↑"));
        assert_eq!(
            picker.key(key(KeyCode::Enter), area),
            PickerAction::Select(current)
        );

        assert_eq!(picker.key(key(KeyCode::Up), area), PickerAction::Continue);
        let action = picker.key(key(KeyCode::F(3)), area);
        assert_eq!(action, PickerAction::Preview(0, previous.clone()));
        dispatch_catalog_action(&picker, &mut controller, action);
        picker.complete(controller.wait_for_completion());
        let preview = draw(&picker).join("\n");
        assert!(preview.contains("Session: previous"));
        assert!(preview.contains("Repair checkout totals"));
        assert!(preview.contains("No committed reply."));

        assert_eq!(picker.key(key(KeyCode::Esc), area), PickerAction::Continue);
        let rows = draw(&picker);
        assert!(rows[2].contains("› Repair checkout totals"));
        assert!(rows[6].contains("current · current yes"));
        assert_eq!(
            picker.key(key(KeyCode::Enter), area),
            PickerAction::Select(previous)
        );
    }

    #[test]
    fn paged_picker_preserves_identity_across_sparse_unicode_search_and_preview() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runtime.db");
        for index in 0..270 {
            let id = SessionId::new(format!("session-{index:03}")).unwrap();
            let mut journal = if index == 0 {
                SqliteRuntimeJournal::create(&path, id).unwrap()
            } else {
                SqliteRuntimeJournal::create_in_database(&path, id).unwrap()
            };
            if index == 260 {
                journal
                    .bind_session_descriptor(&test_descriptor("fixture-model"))
                    .unwrap();
                journal.set_session_name(Some("active preview")).unwrap();
                append_test_input(&mut journal, "original first request with a distinct tail");
            } else if index == 269 {
                journal.set_session_name(Some("İSTANBUL task")).unwrap();
            }
        }
        let current = SessionId::new("session-150").unwrap();
        let mut controller = SessionCatalogController::open(&path, current.clone()).unwrap();
        let mut picker = SessionPicker::paged(current.clone());
        let area = Rect::new(0, 0, 100, 9);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(picker.key(enter, area), PickerAction::Continue);
        picker.complete(controller.wait_for_completion());
        assert_eq!(picker.catalog.len(), 32);
        let paging = picker.paging.as_ref().unwrap();
        assert!(paging.has_previous && paging.has_next);
        let selected = picker.selection.selected;
        assert_eq!(
            picker.catalog[selected - 2].session_id().as_str(),
            "session-148"
        );
        assert_eq!(
            picker.catalog[selected + 1].session_id().as_str(),
            "session-151"
        );

        assert_eq!(picker.key(enter, area), PickerAction::Select(current));

        let action = picker.key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE), area);
        assert_eq!(
            dispatch_catalog_action(&picker, &mut controller, action),
            PickerAction::Continue
        );
        picker.complete(controller.wait_for_completion());
        assert_eq!(
            picker.key(enter, area),
            PickerAction::Select(SessionId::new("session-260").unwrap())
        );
        // The one active Session sorts ahead of the inactive Sessions.
        for _ in 0..15 {
            picker.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE), area);
        }
        let action = picker.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE), area);
        assert_eq!(
            dispatch_catalog_action(&picker, &mut controller, action),
            PickerAction::Continue
        );
        picker.complete(controller.wait_for_completion());
        assert_eq!(
            picker.key(enter, area),
            PickerAction::Select(SessionId::new("session-031").unwrap())
        );
        let action = picker.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE), area);
        dispatch_catalog_action(&picker, &mut controller, action);
        picker.complete(controller.wait_for_completion());
        assert_eq!(
            picker.key(enter, area),
            PickerAction::Select(SessionId::new("session-030").unwrap())
        );

        let action = picker.key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), area);
        dispatch_catalog_action(&picker, &mut controller, action);
        picker.complete(controller.wait_for_completion());
        assert_eq!(
            picker.key(enter, area),
            PickerAction::Select(SessionId::new("session-269").unwrap())
        );

        // Search is deliberately beyond two 128-entry candidate batches:
        // an inactive target keeps the sparse traversal independent of activity.
        let action = picker.paste("i\u{307}stanbul");
        dispatch_catalog_action(&picker, &mut controller, action);
        assert_eq!(picker.key(enter, area), PickerAction::Continue);
        picker.complete(controller.wait_for_completion());
        let target = SessionId::new("session-269").unwrap();
        assert_eq!(
            picker.key(enter, area),
            PickerAction::Select(target.clone())
        );
        let action = picker.key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE), area);
        dispatch_catalog_action(&picker, &mut controller, action);
        picker.complete(controller.wait_for_completion());
        assert!(
            picker
                .selection
                .preview
                .as_ref()
                .unwrap()
                .body
                .contains("No local user request")
        );
        picker.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), area);
        assert_eq!(picker.query(), "i\u{307}stanbul");
        assert_eq!(picker.key(enter, area), PickerAction::Select(target));
        let action = picker.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), area);
        dispatch_catalog_action(&picker, &mut controller, action);
        let action = picker.paste("active preview");
        dispatch_catalog_action(&picker, &mut controller, action);
        picker.complete(controller.wait_for_completion());
        let action = picker.key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE), area);
        dispatch_catalog_action(&picker, &mut controller, action);
        picker.complete(controller.wait_for_completion());
        assert!(
            picker
                .selection
                .preview
                .as_ref()
                .unwrap()
                .body
                .contains("distinct tail")
        );
    }

    #[test]
    fn paged_picker_shows_catalog_errors_without_selecting_a_stale_page() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing.db");
        let current = SessionId::new("current").unwrap();
        let mut controller = SessionCatalogController::open(&path, current.clone()).unwrap();
        let mut picker = SessionPicker::paged(current);
        picker.complete(controller.wait_for_completion());
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 10)).unwrap();
        terminal.draw(|frame| picker.render(frame)).unwrap();
        let screen = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(screen.contains("Could not read Sessions:"));
        assert!(screen.contains("missing.db"));
        let area = Rect::new(0, 0, 100, 10);
        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), area),
            PickerAction::Continue
        );
        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), area),
            PickerAction::Cancel
        );
    }

    #[test]
    fn paged_picker_keeps_selected_identity_during_successive_queries() {
        for select_second_row in [false, true] {
            let (directory, _) = test_catalog_with_activity();
            if select_second_row {
                for (id, name) in [
                    ("a-tie", "Other"),
                    ("m-old", "共同任务"),
                    ("z-tie", "共同任务"),
                ] {
                    SqliteRuntimeJournal::open(
                        directory.path().join("runtime.db"),
                        SessionId::new(id).unwrap(),
                    )
                    .unwrap()
                    .set_session_name(Some(name))
                    .unwrap();
                }
            }
            let current = SessionId::new("z-tie").unwrap();
            let mut controller = SessionCatalogController::open(
                &directory.path().join("runtime.db"),
                current.clone(),
            )
            .unwrap();
            let mut picker = SessionPicker::paged(current.clone());
            let area = Rect::new(0, 0, 100, 12);
            let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
            picker.complete(controller.wait_for_completion());
            if select_second_row {
                let action = picker.key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE), area);
                dispatch_catalog_action(&picker, &mut controller, action);
                picker.complete(controller.wait_for_completion());
                picker.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), area);
            }
            assert_eq!(
                picker.key(enter, area),
                PickerAction::Select(current.clone())
            );

            // Replace the first query without consuming its completion, as happens
            // when typing faster than the catalog worker responds.
            let query = if select_second_row { "共同" } else { "Sh" };
            for character in query.chars() {
                let action = picker.key(
                    KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                    area,
                );
                dispatch_catalog_action(&picker, &mut controller, action);
                assert_eq!(picker.key(enter, area), PickerAction::Continue);
            }
            picker.complete(controller.wait_for_completion());
            assert_eq!(picker.query(), query);
            assert_eq!(picker.key(enter, area), PickerAction::Select(current));
        }
    }

    #[test]
    fn ordinary_picker_orders_activity_and_keeps_original_selection_after_model_filter() {
        let (_directory, sessions) = test_catalog_with_activity();
        assert_eq!(
            sessions
                .iter()
                .map(|session| session.session_id().as_str())
                .collect::<Vec<_>>(),
            vec!["a-tie", "b-unknown", "m-old", "z-tie"]
        );
        assert_eq!(sessions[0].last_activity_milliseconds(), Some(2_000));
        assert_eq!(sessions[1].last_activity_milliseconds(), None);
        assert_eq!(sessions[2].last_activity_milliseconds(), Some(1_000));
        assert_eq!(sessions[3].last_activity_milliseconds(), Some(2_000));
        assert_eq!(filtered_session_indices(&sessions, ""), vec![0, 3, 2, 1]);
        assert_eq!(
            filtered_session_indices(&sessions, "Shared task"),
            vec![0, 3]
        );
        assert_eq!(filtered_session_indices(&sessions, "model-b"), vec![3]);

        let current = SessionId::new("z-tie").unwrap();
        let catalog = PickerCatalog::Sessions(&sessions, &current);
        let mut standalone = IndexPicker::new(catalog);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            standalone.key(enter, 1, catalog),
            IndexPickerAction::Select(3)
        );
        standalone.paste("MoDeL-A", catalog);
        assert_eq!(
            standalone.key(enter, 1, catalog),
            IndexPickerAction::Select(0)
        );

        let mut picker = SessionPicker::new(sessions, current.clone());
        let area = Rect::new(0, 0, 80, 6);
        assert_eq!(
            picker.key(enter, area),
            PickerAction::Select(current.clone())
        );
        picker.paste("Shared task");
        assert_eq!(
            picker.key(enter, area),
            PickerAction::Select(current.clone())
        );
        picker.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), area);
        picker.paste("MODEL-B");
        assert_eq!(picker.key(enter, area), PickerAction::Select(current));
    }

    #[test]
    fn ordinary_picker_shows_three_lines_and_pages_by_visible_rows() {
        let (_directory, sessions) = test_catalog_with_activity();
        assert_eq!(
            session_model_activity(&sessions[0], Some(7_202_000)),
            "Unfinished · Model-A · last activity 2h ago"
        );
        assert_eq!(
            session_model_activity(&sessions[1], Some(7_202_000)),
            "(model unknown) · last activity unknown"
        );
        let current = SessionId::new("z-tie").unwrap();
        let mut picker = SessionPicker::new(sessions, current);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 9)).unwrap();
        terminal.draw(|frame| picker.render(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y| {
            (0..120)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        };
        assert!(row(2).contains("Shared task"));
        assert!(row(3).contains("a-tie · current no"));
        assert!(row(4).contains("Model-A · last activity"));
        assert!(row(5).contains("Shared task"));
        assert!(row(6).contains("z-tie · current yes"));
        assert!(row(7).contains("Unfinished"));
        assert!(row(7).contains("Model-B · last activity"));
        assert_eq!(picker_list_capacity(5), 1);
        assert_eq!(picker_list_capacity(6), 2);
        assert_eq!(picker_list_capacity(8), 2);
        assert_eq!(picker_list_capacity(9), 3);
        assert_eq!(
            list_capacity(
                terminal.size().unwrap().height.saturating_sub(3),
                ROW_HEIGHT
            ),
            2
        );
        let area = Rect::new(0, 0, 120, 9);
        picker.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE), area);
        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), area),
            PickerAction::Select(SessionId::new("b-unknown").unwrap())
        );
    }

    #[test]
    fn named_sessions_keep_preview_search_and_distinct_selection() {
        let alpha_id = SessionId::new("named-alpha").unwrap();
        let beta_id = SessionId::new("named-beta").unwrap();
        let (directory, _) =
            test_project_entry("/work/alpha", &alpha_id, "Model-A", "Fix the parser");
        let path = directory.join("runtime.db");
        let alpha = SqliteRuntimeJournal::open(&path, alpha_id.clone()).unwrap();
        alpha.set_session_name(Some("共同任务")).unwrap();
        drop(alpha);
        let mut beta = SqliteRuntimeJournal::create_in_database(&path, beta_id.clone()).unwrap();
        append_test_input(&mut beta, "Repair deployment");
        beta.set_session_name(Some("共同任务")).unwrap();
        drop(beta);
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE execution_events SET timestamp_milliseconds = CASE WHEN session_id = ?1 THEN 2000 ELSE 1000 END",
                [alpha_id.as_str()],
            )
            .unwrap();
        drop(connection);

        let sessions = SqliteRuntimeJournal::list_sessions(&path).unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(session_description(&sessions[0]), "共同任务");
        assert_eq!(session_description(&sessions[1]), "共同任务");
        assert_eq!(filtered_session_indices(&sessions, "共同任务"), vec![0, 1]);
        assert_eq!(filtered_session_indices(&sessions, "PARSER"), vec![0]);
        assert_eq!(filtered_session_indices(&sessions, "deployment"), vec![1]);

        let mut picker = SessionPicker::new(sessions.clone(), alpha_id.clone());
        picker.paste("共同任务");
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let area = Rect::new(0, 0, 80, 6);
        assert_eq!(
            picker.key(enter, area),
            PickerAction::Select(alpha_id.clone())
        );
        picker.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), area);
        assert_eq!(
            picker.key(enter, area),
            PickerAction::Select(beta_id.clone())
        );

        let entries = vec![
            ProjectSessionEntry::new(PathBuf::from("/work/alpha"), sessions[0].clone()),
            ProjectSessionEntry::new(PathBuf::from("/work/beta"), sessions[1].clone()),
        ];
        assert_eq!(
            filtered_project_session_indices(&entries, "共同任务"),
            vec![0, 1]
        );
        assert_eq!(
            filtered_project_session_indices(&entries, "parser"),
            vec![0]
        );
        assert_eq!(
            filtered_project_session_indices(&entries, "model-a"),
            vec![0]
        );
        assert_eq!(
            filtered_project_session_indices(&entries, "/work/beta"),
            vec![1]
        );
        let catalog = PickerCatalog::Projects(&entries);
        let mut picker = IndexPicker::new(catalog);
        picker.paste("共同任务", catalog);
        picker.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), 1, catalog);
        assert_eq!(picker.key(enter, 1, catalog), IndexPickerAction::Select(1));
        assert_eq!(entries[1].session.session_id(), &beta_id);
        assert_eq!(entries[1].workspace_root, PathBuf::from("/work/beta"));

        let alpha = SqliteRuntimeJournal::open(&path, alpha_id).unwrap();
        alpha.set_session_name(None).unwrap();
        drop(alpha);
        let sessions = SqliteRuntimeJournal::list_sessions(&path).unwrap();
        assert_eq!(sessions[0].name(), None);
        assert_eq!(session_description(&sessions[0]), "Fix the parser");
        assert_eq!(filtered_session_indices(&sessions, "共同任务"), vec![1]);
        assert_eq!(filtered_session_indices(&sessions, "parser"), vec![0]);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn project_picker_returns_original_indices_for_duplicate_session_ids() {
        let session_id = SessionId::new("shared-session-id").unwrap();
        let (alpha_directory, mut alpha) =
            test_project_entry("/home/Alpha", &session_id, "Model-A", "Fix the parser");
        let (beta_directory, mut beta) =
            test_project_entry("/home/Beta", &session_id, "Model-B", "Repair deployment");
        for (directory, entry) in [(&alpha_directory, &mut alpha), (&beta_directory, &mut beta)] {
            let path = directory.join("runtime.db");
            let journal = SqliteRuntimeJournal::open(&path, session_id.clone()).unwrap();
            journal.set_session_name(Some("共同项目")).unwrap();
            drop(journal);
            entry.session = SqliteRuntimeJournal::list_sessions(&path)
                .unwrap()
                .remove(0);
        }
        let entries = vec![alpha, beta];
        let catalog = PickerCatalog::Projects(&entries);
        let mut picker = IndexPicker::new(catalog);

        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), 1, catalog),
            IndexPickerAction::Continue
        );
        assert_eq!(
            picker.key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                1,
                catalog
            ),
            IndexPickerAction::Select(1)
        );
        picker.paste("共同项目", catalog);
        assert_eq!(catalog.filtered_indices(&picker.query), vec![0, 1]);
        assert_eq!(
            picker.key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                1,
                catalog
            ),
            IndexPickerAction::Select(1)
        );
        picker.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), 1, catalog);
        picker.paste("BETA\n\t\u{1b}", catalog);
        assert_eq!(picker.query, "BETA");
        assert_eq!(catalog.filtered_indices(&picker.query), vec![1]);
        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE), 1, catalog),
            IndexPickerAction::Preview(1)
        );
        assert_eq!(
            picker.key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                1,
                catalog
            ),
            IndexPickerAction::Select(1)
        );
        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), 1, catalog),
            IndexPickerAction::Continue
        );
        assert_eq!(
            picker.key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                1,
                catalog
            ),
            IndexPickerAction::Select(1)
        );
        picker.paste("model-a", catalog);
        assert_eq!(catalog.filtered_indices(&picker.query), vec![0]);
        assert_eq!(
            picker.key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                1,
                catalog
            ),
            IndexPickerAction::Select(0)
        );
        std::fs::remove_dir_all(alpha_directory).unwrap();
        std::fs::remove_dir_all(beta_directory).unwrap();
    }

    #[test]
    fn draft_filter_ignores_matching_paths_and_request_text_in_both_catalogs() {
        let id = SessionId::new("draft-notes").unwrap();
        let (directory, entry) = test_project_entry("/work/has:draft", &id, "fixture", "has:draft");
        let mut journal = SqliteRuntimeJournal::open(directory.join("runtime.db"), id).unwrap();
        journal.save_input_draft("unsent".into(), vec![]).unwrap();
        let with_draft = SqliteRuntimeJournal::list_sessions(directory.join("runtime.db"))
            .unwrap()
            .pop()
            .unwrap();
        let sessions = [entry.session.clone(), with_draft.clone()];
        assert_eq!(filtered_session_indices(&sessions, "draft"), vec![0, 1]);
        assert_eq!(filtered_session_indices(&sessions, "HAS:DRAFT"), vec![1]);
        let entries = [
            entry,
            ProjectSessionEntry::new("/work/notes".into(), with_draft),
        ];
        assert_eq!(
            filtered_project_session_indices(&entries, "work has:draft"),
            vec![1]
        );
        drop(journal);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn settled_local_commands_and_reviews_leave_unfinished_search() {
        use codepursuit_protocol::{
            EffectOutcome, LocalShellOutcomeCommittedPayload, LocalShellScope,
            LocalShellStartedPayload, ReviewOutcomeCommittedPayload, ReviewStartedPayload,
            Revision, WorkspaceId,
        };
        for (i, (outcome, expected)) in [
            (EffectOutcome::Applied, ""),
            (EffectOutcome::Failed, "Failed"),
            (EffectOutcome::TimedOut, "Interrupted"),
            (EffectOutcome::Cancelled, "Interrupted"),
            (EffectOutcome::OutcomeUnknown, "Outcome unknown"),
        ]
        .into_iter()
        .enumerate()
        {
            for review in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let path = directory.path().join("runtime.db");
                let turn_id = TurnId::new(format!("local-{i}")).unwrap();
                let mut journal =
                    SqliteRuntimeJournal::create(&path, SessionId::new("local").unwrap()).unwrap();
                let start = CommandId::new("start").unwrap();
                let finish = CommandId::new("finish").unwrap();
                if review {
                    journal
                        .commit_review_started(
                            start,
                            Revision(0),
                            ReviewStartedPayload {
                                turn_id: turn_id.clone(),
                                workspace_id: WorkspaceId::new("root").unwrap(),
                                target: "workspace".to_owned(),
                                task: "read".to_owned(),
                                scope: "workspace".to_owned(),
                                resolved_base: None,
                                resolved_head: None,
                                branch: None,
                                selected_paths: vec![],
                                child_session_id: SessionId::new("child").unwrap(),
                                provider: "fixture".to_owned(),
                                model: "fixture".to_owned(),
                            },
                        )
                        .unwrap();
                } else {
                    journal
                        .commit_local_shell_started(
                            start,
                            Revision(0),
                            LocalShellStartedPayload {
                                turn_id: turn_id.clone(),
                                command: "echo local".to_owned(),
                                scope: LocalShellScope::Workspace,
                            },
                        )
                        .unwrap();
                }
                let pending = SqliteRuntimeJournal::list_sessions(&path).unwrap();
                assert_eq!(filtered_session_indices(&pending, "unfinished"), vec![0]);
                if review {
                    journal
                        .commit_review_outcome(
                            finish,
                            Revision(1),
                            ReviewOutcomeCommittedPayload {
                                turn_id,
                                outcome,
                                result: None,
                            },
                        )
                        .unwrap();
                } else {
                    journal
                        .commit_local_shell_outcome(
                            finish,
                            Revision(1),
                            LocalShellOutcomeCommittedPayload {
                                turn_id,
                                outcome,
                                result: None,
                            },
                        )
                        .unwrap();
                }
                let done = SqliteRuntimeJournal::list_sessions(&path).unwrap();
                let label = if !review && outcome == EffectOutcome::OutcomeUnknown {
                    "Recovery required"
                } else {
                    expected
                };
                assert_eq!(
                    session_status(&done[0]),
                    label,
                    "review={review}, outcome={outcome:?}"
                );
                assert!(filtered_session_indices(&done, "unfinished").is_empty());
            }
        }
    }

    #[test]
    fn project_search_combines_root_recent_request_and_unsent_status_without_draft_text() {
        let id = SessionId::new("checkout").unwrap();
        let (directory, _) = test_project_entry("/work/maple", &id, "fixture", "rounding");
        let path = directory.join("runtime.db");
        let mut journal = SqliteRuntimeJournal::open(&path, id).unwrap();
        let revision = journal.projection().revision();
        let turn_id = TurnId::new("picker-turn").unwrap();
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision: revision,
                action: ReducerAction::AcceptTurnInputAndStartModelAttempt {
                    turn_id: turn_id.clone(),
                    attempt_id: codepursuit_protocol::ModelAttemptId::new("import").unwrap(),
                },
            },
        )
        .unwrap();
        journal
            .commit(
                CommandId::new("picker-guidance").unwrap(),
                revision,
                reduction,
                vec![SemanticLedgerEntry::UserInputAccepted {
                    turn_id,
                    source: TurnInputSource::User,
                    input: "stdin 导入结算记录".to_owned(),
                    attachments: Vec::new(),
                }],
            )
            .unwrap();
        journal.set_session_name(Some("结算回归")).unwrap();
        journal
            .save_input_draft("unpublished-text".into(), vec![])
            .unwrap();
        drop(journal);
        let session = SqliteRuntimeJournal::list_sessions(&path)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            session_description(&session),
            "结算回归 · stdin 导入结算记录"
        );
        let entries = vec![
            ProjectSessionEntry::new("/work/maple".into(), session.clone()),
            ProjectSessionEntry::new("/work/orchid".into(), session),
        ];
        assert_eq!(
            filtered_project_session_indices(&entries, "ORCHID STDIN draft"),
            vec![1]
        );
        assert_eq!(
            filtered_project_session_indices(&entries, "maple 结算 rounding"),
            vec![0]
        );
        assert!(filtered_project_session_indices(&entries, "unpublished-text").is_empty());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn project_filter_searches_roots_saved_models_and_local_requests() {
        let session_id = SessionId::new("shared-session-id").unwrap();
        let (alpha_directory, alpha) =
            test_project_entry("/home/Alpha", &session_id, "Model-A", "Fix the parser");
        let (beta_directory, beta) =
            test_project_entry("/home/Beta", &session_id, "Model-B", "Repair deployment");
        let entries = vec![alpha, beta];

        assert_eq!(filtered_project_session_indices(&entries, "ALPHA"), vec![0]);
        assert_eq!(
            filtered_project_session_indices(&entries, "model-B"),
            vec![1]
        );
        assert_eq!(
            filtered_project_session_indices(&entries, "parser"),
            vec![0]
        );
        assert_eq!(
            filtered_project_session_indices(&entries, "deployment"),
            vec![1]
        );
        assert_eq!(
            filtered_project_session_indices(&entries, "shared-session-id"),
            vec![0, 1]
        );
        assert!(filtered_project_session_indices(&entries, "unrelated").is_empty());
        // Both pickers search the saved Session model.
        assert_eq!(
            filtered_session_indices(std::slice::from_ref(&entries[0].session), "Model-A"),
            vec![0]
        );
        std::fs::remove_dir_all(alpha_directory).unwrap();
        std::fs::remove_dir_all(beta_directory).unwrap();
    }

    #[test]
    fn project_rows_show_saved_metadata_and_sanitize_single_line_text() {
        let session_id = SessionId::new("metadata-session").unwrap();
        let root = "/home/项目\n\t\u{1b}[2J";
        let (directory, entry) =
            test_project_entry(root, &session_id, "saved-model", "Fix 👩‍💻 parser\n\u{1b}[2J");
        let activity = entry.session.last_activity_milliseconds().unwrap();
        let metadata = project_session_metadata(&entry, Some(activity + 7_200_000));

        assert_eq!(
            project_workspace_line(&entry, 120),
            "     /home/项目\\n\\t\\u{001B}[2J"
        );
        assert!(metadata.contains("saved-model · last activity 2h ago · metadata-session"));
        assert_eq!(
            session_description(&entry.session),
            "Fix 👩‍💻 parser \\u{001B}[2J"
        );
        assert!(!metadata.chars().any(char::is_control));

        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 8)).unwrap();
        let entries = vec![entry];
        let picker = IndexPicker::new(PickerCatalog::Projects(&entries));
        terminal
            .draw(|frame| picker.render(frame, PickerCatalog::Projects(&entries)))
            .unwrap();
        let displayed: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(displayed.contains("/home/"));
        assert!(displayed.contains("\\n\\t\\u{001B}[2J"));
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.symbol() == "项")
        );
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.symbol() == "目")
        );
        assert!(displayed.contains("saved-model · last activity"));
        assert!(!displayed.chars().any(char::is_control));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn project_picker_handles_narrow_unicode_roots_and_query_tails() {
        let session_id = SessionId::new("narrow-project-session").unwrap();
        let (directory, entry) = test_project_entry(
            "/home/a very long project directory/界/👩‍💻",
            &session_id,
            "saved-model",
            "Fix Unicode rendering",
        );
        assert_eq!(project_workspace_line(&entry, 8), "     …👩‍💻");
        assert_eq!(project_workspace_line(&entry, 8).width(), 8);
        let entries = vec![entry];
        let catalog = PickerCatalog::Projects(&entries);
        let mut picker = IndexPicker::new(catalog);
        picker.query = format!("{}👩‍💻", "long-query-".repeat(8));
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(12, 8)).unwrap();
        terminal
            .draw(|frame| picker.render(frame, catalog))
            .unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.symbol() == "👩‍💻")
        );
        picker.query.clear();
        let mut tiny = Terminal::new(ratatui::backend::TestBackend::new(1, 1)).unwrap();
        tiny.draw(|frame| picker.render(frame, catalog)).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn activity_labels_are_relative_and_honest_about_unknown_or_future_values() {
        assert_eq!(activity_label(None, Some(0)), "unknown");
        assert_eq!(activity_label(Some(123), None), "123 ms Unix");
        assert_eq!(activity_label(Some(60_000), Some(119_999)), "just now");
        assert_eq!(activity_label(Some(0), Some(60_000)), "1m ago");
        assert_eq!(activity_label(Some(0), Some(7_200_000)), "2h ago");
        assert_eq!(activity_label(Some(0), Some(172_800_000)), "2d ago");
        assert_eq!(
            activity_label(Some(1), Some(0)),
            "in <1m (future timestamp)"
        );
        assert_eq!(
            activity_label(Some(7_200_000), Some(0)),
            "in 2h (future timestamp)"
        );
        assert!(activity_label(Some(i64::MIN), Some(i64::MAX)).ends_with("d ago"));
    }

    #[test]
    fn empty_project_catalog_does_not_initialize_the_terminal() {
        assert_eq!(
            select_project_session_paged(&[], &[]).unwrap(),
            ProjectPickerResult::Empty { issues: Vec::new() }
        );
    }

    #[test]
    fn picker_enter_selects_the_current_session() {
        let current = SessionId::new("current").unwrap();
        let (directory, sessions) = test_catalog(&current);
        let mut picker = SessionPicker::new(sessions, current.clone());

        assert_eq!(
            picker.key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                Rect::new(0, 0, 80, 6)
            ),
            PickerAction::Select(current)
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn picker_escape_cancels_when_the_filter_is_empty() {
        let current = SessionId::new("current").unwrap();
        let mut picker = SessionPicker::new(Vec::new(), current);

        assert_eq!(
            picker.key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                Rect::new(0, 0, 80, 6)
            ),
            PickerAction::Cancel
        );
    }

    #[test]
    fn picker_escape_clears_the_filter_before_cancelling() {
        let current = SessionId::new("current").unwrap();
        let mut picker = SessionPicker::new(Vec::new(), current);

        assert_eq!(
            picker.key(
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
                Rect::new(0, 0, 80, 6)
            ),
            PickerAction::Continue
        );
        assert_eq!(picker.selection.query, "x");
        assert_eq!(
            picker.key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                Rect::new(0, 0, 80, 6)
            ),
            PickerAction::Continue
        );
        assert!(picker.selection.query.is_empty());
        assert_eq!(
            picker.key(
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                Rect::new(0, 0, 80, 6)
            ),
            PickerAction::Cancel
        );
    }

    #[test]
    fn picker_paste_filters_controls_without_triggering_selection() {
        let current = SessionId::new("current").unwrap();
        let (directory, sessions) = test_catalog(&current);
        let mut picker = SessionPicker::new(sessions, current.clone());

        picker.paste("current\n\t\u{1b}");

        assert_eq!(picker.selection.query, "current");
        assert_eq!(
            picker.key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                Rect::new(0, 0, 80, 6)
            ),
            PickerAction::Select(current)
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn project_footer_clears_filtered_footer_at_100_columns() {
        let current = SessionId::new("current").unwrap();
        let mut picker = SessionPicker::new(Vec::new(), current);
        picker.enable_projects();
        picker.paste("nonempty filter");
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| picker.render(frame)).unwrap();
        let footer = (0..100)
            .map(|x| terminal.backend().buffer()[(x, 29)].symbol())
            .collect::<String>();
        let expected = " Ctrl+A: all projects · F3 preview · Enter resume · Esc/Ctrl+C cancel ";
        assert_eq!(footer, format!("{expected:<100}"));
        assert_eq!(picker.selection.query, "nonempty filter");
    }

    #[test]
    fn preview_keeps_background_check_results_in_the_selected_snapshot() {
        use codepursuit_storage::SessionCatalogReader;
        use serde_json::json;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runtime.db");
        let id = SessionId::new("checkout").unwrap();
        let mut journal = SqliteRuntimeJournal::create(&path, id.clone()).unwrap();
        append_test_input(&mut journal, "Check stdin totals.");
        let sessions = SqliteRuntimeJournal::list_sessions(&path).unwrap();
        let catalog = PickerCatalog::Sessions(&sessions, &id);
        let db = rusqlite::Connection::open(&path).unwrap();
        // Seed the fields read by F3. The launch and process exit are separate records.
        let intent = json!({"kind":"ToolIntentRecorded","payload":{
            "attempt_id":"a","intent":{"digest":"d","effects":[{"effect_id":"e"}],
            "principal":{"kind":"Builtin","id":codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1},
            "normalized_operation":"verification.run",
            "normalized_arguments":json!({"argv":["sh","check.sh"],"background":true}).to_string()}}});
        let launch = json!({"kind":"ToolEffectOutcomeRecorded","payload":{
            "attempt_id":"a","effect_id":"e","intent_digest":"d","outcome":"Applied"}});
        for (sequence, event) in [(2, intent), (3, launch)] {
            db.execute(
                "INSERT INTO execution_events(session_id, sequence, event_id, command_id,
                    ordinal, turn_id, timestamp_milliseconds, timestamp_source, payload_json)
                 VALUES ('checkout', ?1, ?2, 'picker-input', ?1, 'picker-turn', 0, 'fixture', ?3)",
                rusqlite::params![sequence, format!("event-{sequence}"), event.to_string()],
            )
            .unwrap();
        }
        db.execute_batch(
            "INSERT INTO background_process_tasks(session_id, task_id, turn_id, attempt_id,
                tool_call_id, effect_id, intent_digest, program, sandbox_level, filesystem_scope,
                network_scope, timeout_ms, state, ready, created_at_milliseconds, updated_at_milliseconds)
             VALUES ('checkout', 'check', 'picker-turn', 'a', 'call', 'e', 'd', 'sh',
                'strong', 'workspace', 'denied', 30000, 'running', 1, 0, 0)",
        )
        .unwrap();
        let preview = |reader: &SessionCatalogReader| {
            catalog.preview_body(0, Ok(reader.resume_preview(&id).unwrap()))
        };
        let running = SessionCatalogReader::open(&path).unwrap();
        for (terminal, expected) in [
            (json!({"exit_code":0}), "passed · exit 0"),
            (json!({"exit_code":7}), "failed · exit 7"),
            (json!({"exit_code":null}), "failed · exit unknown"),
            (json!({}), "no conclusion · exit unknown"),
        ] {
            db.execute(
                "UPDATE background_process_tasks SET state = 'exited', terminal_json = ?1",
                [terminal.to_string()],
            )
            .unwrap();
            let body = preview(&SessionCatalogReader::open(&path).unwrap());
            assert!(
                body.contains(&format!("{expected} · background · sh check.sh")),
                "{body}"
            );
        }
        let body = preview(&running);
        assert!(
            body.contains("background · running · sh check.sh"),
            "{body}"
        );
    }

    #[test]
    fn repeated_request_labels_the_reply_as_the_latest() {
        let (_directory, sessions) = test_catalog_with_activity();
        let catalog = PickerCatalog::Sessions(&sessions, sessions[0].session_id());
        let prompt = "Check stdin totals.";
        let body = catalog.preview_body(
            0,
            Ok(Some(SessionResumePreview {
                first: codepursuit_storage::SessionFirstRequestPreview {
                    text: prompt.into(),
                    truncated: false,
                },
                latest: Some(prompt.into()),
                reply: Some("Second failed.".into()),
                check: None,
            })),
        );
        assert!(
            body.contains(
                "Latest request:\nCheck stdin totals.\n\nReply to this request:\nSecond failed."
            ),
            "{body}"
        );
        assert_eq!(body.matches(prompt).count(), 1);
    }

    #[test]
    fn first_request_preview_keeps_filter_and_selection_and_scrolls_long_unicode() {
        let (_directory, sessions) = test_catalog_with_activity();
        let current = SessionId::new("a-tie").unwrap();
        let selected = SessionId::new("z-tie").unwrap();
        let mut picker = SessionPicker::new(sessions, current);
        let area = Rect::new(0, 0, 40, 10);
        picker.paste("Shared task");
        picker.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), area);
        let action = picker.key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE), area);
        assert_eq!(action, PickerAction::Preview(3, selected.clone()));

        picker.set_preview(
            3,
            Ok(Some(SessionResumePreview {
                latest: None,
                reply: None,
                check: None,
                first: codepursuit_storage::SessionFirstRequestPreview {
                    text: format!("{}\nsecond line\nTAIL-AFTER-240", "界".repeat(300)),
                    truncated: true,
                },
            })),
        );
        picker.paste("ignored paste");
        picker.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), area);
        picker.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), area);
        assert_eq!(picker.selection.query, "Shared task");
        assert_eq!(picker.selection.selected, 1);

        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(40, 10)).unwrap();
        terminal.draw(|frame| picker.render(frame)).unwrap();
        let screen = |terminal: &Terminal<ratatui::backend::TestBackend>| {
            (0..10)
                .map(|y| {
                    (0..40)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let first_screen = screen(&terminal);
        assert!(first_screen.contains("Name: Shared task"));
        assert!(first_screen.contains("Session: z-tie"));
        assert!(first_screen.contains("Model: Model-B · revision 1 · cursor"));
        assert!(!first_screen.contains("TAIL-AFTER-240"));

        picker.key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE), area);
        assert!(picker.selection.preview.as_ref().unwrap().scroll > 0);
        picker.key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), area);
        terminal.draw(|frame| picker.render(frame)).unwrap();
        let last_screen = screen(&terminal);
        assert!(last_screen.contains("TAIL-AFTER-240"));
        assert!(last_screen.contains("First request preview truncated"));
        picker.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE), area);
        picker.key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE), area);
        assert_eq!(picker.selection.preview.as_ref().unwrap().scroll, 0);
        picker.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), area);
        assert_eq!(picker.selection.query, "Shared task");
        assert_eq!(picker.selection.selected, 1);
        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), area),
            PickerAction::Select(selected.clone())
        );
        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE), area),
            PickerAction::Preview(3, selected)
        );
        picker.set_preview(3, Ok(None));
        picker.key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE), area);
        assert!(picker.selection.preview.is_none());
        assert_eq!(picker.selection.query, "Shared task");
        assert_eq!(picker.selection.selected, 1);
    }

    #[test]
    fn first_request_preview_displays_absence_and_sanitized_error_without_leaving_picker() {
        let current = SessionId::new("current").unwrap();
        let (directory, sessions) = test_catalog(&current);
        let mut picker = SessionPicker::new(sessions, current);
        let area = Rect::new(0, 0, 80, 12);
        picker.set_preview(0, Ok(None));
        assert!(
            picker
                .selection
                .preview
                .as_ref()
                .unwrap()
                .body
                .contains("No local user request")
        );
        picker.set_preview(
            0,
            Ok(Some(SessionResumePreview {
                latest: None,
                reply: None,
                check: None,
                first: codepursuit_storage::SessionFirstRequestPreview {
                    text: String::new(),
                    truncated: false,
                },
            })),
        );
        assert!(
            picker
                .selection
                .preview
                .as_ref()
                .unwrap()
                .body
                .contains("Empty first request")
        );
        picker.set_preview(0, Err("database unavailable: \u{1b}[31m".to_owned()));
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| picker.render(frame)).unwrap();
        let screen = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(
            screen.contains("Could not read session preview: database unavailable: \\u{001B}[31m")
        );
        assert_eq!(
            picker.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), area),
            PickerAction::Continue
        );
        assert!(picker.selection.preview.is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn visible_window_stays_at_start_until_selection_reaches_the_edge() {
        assert_eq!(visible_window(0, 8, 3), 0..3);
        assert_eq!(visible_window(2, 8, 3), 0..3);
    }

    #[test]
    fn visible_window_scrolls_with_the_selection() {
        assert_eq!(visible_window(3, 8, 3), 1..4);
        assert_eq!(visible_window(7, 8, 3), 5..8);
    }

    #[test]
    fn visible_window_uses_the_whole_short_list() {
        assert_eq!(visible_window(1, 2, 5), 0..2);
    }

    #[test]
    fn session_filter_matches_session_and_lineage_identifiers() {
        assert!(session_matches(
            "child-session",
            "child task",
            None,
            "child"
        ));
        assert!(session_matches(
            "child-session",
            "child task",
            Some(("Parent-Session", "checkpoint-1")),
            "parent"
        ));
        assert!(session_matches(
            "child-session",
            "child task",
            Some(("parent-session", "Checkpoint-1")),
            "checkpoint-1"
        ));
        assert!(!session_matches(
            "child-session",
            "child task",
            Some(("parent-session", "checkpoint-1")),
            "unrelated"
        ));
    }

    #[test]
    fn session_filter_matches_first_input_preview() {
        assert!(session_matches(
            "session",
            "Fix the parser regression",
            None,
            "parser"
        ));
        assert!(!session_matches(
            "session",
            "Fix the parser regression",
            None,
            "deployment"
        ));
    }

    #[test]
    fn session_filter_matches_unicode_task_description() {
        assert!(session_matches("session", "整理 👩‍💻 文档", None, "👩‍💻"));
    }

    #[test]
    fn narrow_picker_shows_query_tail_without_splitting_a_grapheme() {
        let query = format!("{}👩‍💻", "long-query-".repeat(8));
        assert_eq!(query_suffix(&query, 2), "👩‍💻");
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(30, 8)).unwrap();
        let configured = SessionId::new("configured").unwrap();
        terminal
            .draw(|frame| {
                render_picker(
                    frame,
                    PickerCatalog::Sessions(&[], &configured),
                    &[],
                    0,
                    &query,
                )
            })
            .unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.symbol() == "👩‍💻")
        );
    }

    #[test]
    fn empty_session_filter_matches_everything() {
        assert!(session_matches("session", "task", None, ""));
    }

    #[test]
    fn preserve_selection_tracks_the_same_catalog_entry_across_filters() {
        assert_eq!(preserve_selection(&[1, 4, 7], 1, &[4, 7]), 0);
        assert_eq!(preserve_selection(&[1, 4, 7], 2, &[1, 7]), 1);
        assert_eq!(preserve_selection(&[1, 4, 7], 1, &[1, 7]), 0);
    }

    #[test]
    fn backspace_removes_one_grapheme() {
        let mut query = "id👩‍💻".to_owned();
        assert!(pop_last_grapheme(&mut query));
        assert_eq!(query, "id");
        assert!(pop_last_grapheme(&mut query));
        assert_eq!(query, "i");
    }
}
