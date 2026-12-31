use crate::session_picker::{catalog_session_matches, project_session_matches};
use codepursuit_protocol::SessionId;
use codepursuit_storage::{
    SessionCatalogCursor, SessionCatalogDirection, SessionCatalogEntry, SessionCatalogReader,
    SessionResumePreview, SqliteInterruptHandle,
};
use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

const CANDIDATE_BATCH: usize = 128;
const MATCHING_PAGE: usize = 32;

/// One discovered project, retained in discovery order for the life of a picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectCatalogSource {
    pub database_path: PathBuf,
    pub workspace_root: PathBuf,
    pub config_path: PathBuf,
}

/// Session IDs are unique within a source, not across projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectSessionKey {
    pub source_index: usize,
    pub session_id: SessionId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectPickerResult {
    Selected(ProjectSessionKey),
    Cancelled,
    Empty { issues: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProjectPosition {
    First {
        preferred: Option<ProjectSessionKey>,
    },
    Next(ProjectSessionKey),
    Previous(ProjectSessionKey),
    Last,
}

pub(crate) struct ProjectRow {
    pub(crate) key: ProjectSessionKey,
    pub(crate) workspace_root: PathBuf,
    pub(crate) session: SessionCatalogEntry,
}

pub(crate) struct ProjectPage {
    pub(crate) entries: Vec<ProjectRow>,
    pub(crate) selected: usize,
    pub(crate) has_previous: bool,
    pub(crate) has_next: bool,
    pub(crate) issues: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CatalogPosition {
    First { preferred: Option<SessionId> },
    Next(SessionId),
    Previous(SessionId),
    Last,
}

pub(crate) struct MatchingPage {
    pub(crate) entries: Vec<SessionCatalogEntry>,
    pub(crate) selected: usize,
    pub(crate) has_previous: bool,
    pub(crate) has_next: bool,
}

pub(crate) enum CatalogCompletion {
    Page(Result<MatchingPage, String>),
    Preview {
        index: usize,
        result: Result<Option<SessionResumePreview>, String>,
    },
    ProjectPage(Result<ProjectPage, String>),
    ProjectPreview {
        index: usize,
        result: Result<Option<SessionResumePreview>, String>,
    },
}

enum Request {
    Page {
        query: String,
        position: CatalogPosition,
    },
    Preview {
        index: usize,
        session_id: SessionId,
    },
    ProjectPage {
        query: String,
        position: ProjectPosition,
    },
    ProjectPreview {
        index: usize,
        key: ProjectSessionKey,
    },
}

#[derive(Default)]
struct Slot {
    sequence: u64,
    pending: Option<(u64, Request)>,
    completed: Option<(u64, CatalogCompletion)>,
    stopped: bool,
    interrupt: Option<SqliteInterruptHandle>,
}

#[derive(Default)]
struct Shared {
    slot: Mutex<Slot>,
    changed: Condvar,
}

/// Owns one snapshot reader on a worker. Neither the reader nor the worker
/// is included in the picker state copied to the renderer.
pub(crate) struct SessionCatalogController {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl SessionCatalogController {
    pub(crate) fn open(path: &Path, current: SessionId) -> io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let worker_shared = Arc::clone(&shared);
        let path = path.to_path_buf();
        let worker = thread::Builder::new()
            .name("session-catalog".to_owned())
            .spawn(move || run_worker(&path, &worker_shared))?;
        let mut controller = Self {
            shared,
            worker: Some(worker),
        };
        controller.page(
            String::new(),
            CatalogPosition::First {
                preferred: Some(current),
            },
        );
        Ok(controller)
    }

    pub(crate) fn page(&mut self, query: String, position: CatalogPosition) {
        self.submit(Request::Page { query, position });
    }

    pub(crate) fn open_projects(
        sources: Vec<ProjectCatalogSource>,
        issues: Vec<String>,
    ) -> io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("session-catalog".to_owned())
            .spawn(move || run_project_worker(sources, issues, &worker_shared))?;
        let mut controller = Self {
            shared,
            worker: Some(worker),
        };
        controller.project_page(String::new(), ProjectPosition::First { preferred: None });
        Ok(controller)
    }

    pub(crate) fn project_page(&mut self, query: String, position: ProjectPosition) {
        self.submit(Request::ProjectPage { query, position });
    }

    pub(crate) fn project_preview(&mut self, index: usize, key: ProjectSessionKey) {
        self.submit(Request::ProjectPreview { index, key });
    }

    pub(crate) fn preview(&mut self, index: usize, session_id: SessionId) {
        self.submit(Request::Preview { index, session_id });
    }

    fn submit(&mut self, request: Request) {
        let mut slot = self
            .shared
            .slot
            .lock()
            .expect("session catalog lock poisoned");
        slot.sequence = slot.sequence.wrapping_add(1);
        let sequence = slot.sequence;
        slot.pending = Some((sequence, request));
        slot.completed = None;
        self.shared.changed.notify_one();
    }

    pub(crate) fn cancel_pending(&mut self) {
        let mut slot = self
            .shared
            .slot
            .lock()
            .expect("session catalog lock poisoned");
        slot.sequence = slot.sequence.wrapping_add(1);
        slot.pending = None;
        slot.completed = None;
    }

    pub(crate) fn take_completed(&mut self) -> Option<CatalogCompletion> {
        let mut slot = self
            .shared
            .slot
            .lock()
            .expect("session catalog lock poisoned");
        let (sequence, completion) = slot.completed.take()?;
        (sequence == slot.sequence).then_some(completion)
    }

    #[cfg(test)]
    pub(crate) fn wait_for_completion(&mut self) -> CatalogCompletion {
        let mut slot = self
            .shared
            .slot
            .lock()
            .expect("session catalog lock poisoned");
        while slot.completed.is_none() {
            let (next, timeout) = self
                .shared
                .changed
                .wait_timeout(slot, std::time::Duration::from_secs(30))
                .expect("session catalog lock poisoned");
            slot = next;
            assert!(
                !timeout.timed_out(),
                "session catalog worker did not complete"
            );
        }
        let (sequence, completion) = slot.completed.take().expect("completion available");
        assert_eq!(sequence, slot.sequence);
        completion
    }
}

impl Drop for SessionCatalogController {
    fn drop(&mut self) {
        {
            let mut slot = self
                .shared
                .slot
                .lock()
                .expect("session catalog lock poisoned");
            slot.stopped = true;
            slot.pending = None;
            self.shared.changed.notify_all();
            if let Some(interrupt) = &slot.interrupt {
                interrupt.interrupt();
            }
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_worker(path: &Path, shared: &Shared) {
    let reader = SessionCatalogReader::open(path).map_err(|error| error.to_string());
    if let Ok(reader) = &reader {
        let mut slot = shared.slot.lock().expect("session catalog lock poisoned");
        if slot.stopped {
            return;
        }
        slot.interrupt = Some(reader.interrupt_handle());
    }
    loop {
        let (sequence, request) = {
            let mut slot = shared.slot.lock().expect("session catalog lock poisoned");
            while !slot.stopped && slot.pending.is_none() {
                slot = shared
                    .changed
                    .wait(slot)
                    .expect("session catalog lock poisoned");
            }
            if slot.stopped {
                return;
            }
            slot.pending.take().expect("pending request")
        };
        let completion = match request {
            Request::Page { query, position } => {
                let result = match &reader {
                    Ok(reader) => search_page(reader, shared, sequence, &query, position),
                    Err(error) => Some(Err(error.clone())),
                };
                result.map(CatalogCompletion::Page)
            }
            Request::Preview { index, session_id } => {
                let result = match &reader {
                    Ok(reader) => reader
                        .resume_preview(&session_id)
                        .map_err(|error| error.to_string()),
                    Err(error) => Err(error.clone()),
                };
                Some(CatalogCompletion::Preview { index, result })
            }
            Request::ProjectPage { .. } | Request::ProjectPreview { .. } => {
                unreachable!("ordinary catalog request")
            }
        };
        if let Some(completion) = completion {
            publish_completion(shared, sequence, completion);
        }
    }
}

// A failed source keeps its original position in `sources` and `readers`.
// Opening each valid reader once fixes that database's view for this picker.
fn run_project_worker(
    sources: Vec<ProjectCatalogSource>,
    mut issues: Vec<String>,
    shared: &Shared,
) {
    let mut readers = Vec::with_capacity(sources.len());
    for source in &sources {
        if shared
            .slot
            .lock()
            .expect("session catalog lock poisoned")
            .stopped
        {
            return;
        }
        let reader = match std::fs::symlink_metadata(&source.database_path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(_) => {
                issues.push(project_issue(
                    source,
                    "Session database could not be inspected",
                ));
                None
            }
            Ok(_) => match std::fs::metadata(&source.database_path) {
                Err(_) => {
                    issues.push(project_issue(
                        source,
                        "Session database could not be inspected",
                    ));
                    None
                }
                Ok(metadata) if !metadata.is_file() => {
                    issues.push(project_issue(
                        source,
                        "Session database is not a regular file",
                    ));
                    None
                }
                Ok(_) => match SessionCatalogReader::open(&source.database_path) {
                    Ok(reader) => Some(reader),
                    Err(error) => {
                        issues.push(project_issue(
                            source,
                            &format!("Session database catalog could not be read: {error}"),
                        ));
                        None
                    }
                },
            },
        };
        readers.push(reader);
    }
    loop {
        let (sequence, request) = {
            let mut slot = shared.slot.lock().expect("session catalog lock poisoned");
            while !slot.stopped && slot.pending.is_none() {
                slot = shared
                    .changed
                    .wait(slot)
                    .expect("session catalog lock poisoned");
            }
            if slot.stopped {
                return;
            }
            slot.pending.take().expect("pending request")
        };
        let context = ProjectSearch {
            sources: &sources,
            readers: &readers,
            shared,
            sequence,
        };
        let completion = match request {
            Request::ProjectPage { query, position } => context
                .page(&query, position, &issues)
                .map(CatalogCompletion::ProjectPage),
            Request::ProjectPreview { index, key } => {
                let result = context.reader(&key).and_then(|reader| {
                    if !context.activate(reader) {
                        return Err("Session catalog request cancelled".to_owned());
                    }
                    reader
                        .resume_preview(&key.session_id)
                        .map_err(|error| context.source_error(key.source_index, &error.to_string()))
                });
                Some(CatalogCompletion::ProjectPreview { index, result })
            }
            Request::Page { .. } | Request::Preview { .. } => {
                unreachable!("project catalog request")
            }
        };
        if let Some(completion) = completion {
            publish_completion(shared, sequence, completion);
        }
    }
}

fn project_issue(source: &ProjectCatalogSource, message: &str) -> String {
    format!(
        "{}: {}",
        crate::terminal_text::terminal_text(&source.config_path.display().to_string()),
        crate::terminal_text::terminal_text(message)
    )
}

struct ProjectSearch<'a> {
    sources: &'a [ProjectCatalogSource],
    readers: &'a [Option<SessionCatalogReader>],
    shared: &'a Shared,
    sequence: u64,
}

struct ProjectBuffer {
    source_index: usize,
    entries: VecDeque<SessionCatalogEntry>,
    cursor: Option<SessionCatalogCursor>,
    has_more: bool,
}

impl ProjectSearch<'_> {
    fn activate(&self, reader: &SessionCatalogReader) -> bool {
        let mut slot = self
            .shared
            .slot
            .lock()
            .expect("session catalog lock poisoned");
        if slot.stopped || slot.sequence != self.sequence {
            return false;
        }
        slot.interrupt = Some(reader.interrupt_handle());
        true
    }

    fn source_error(&self, index: usize, error: &str) -> String {
        project_issue(&self.sources[index], error)
    }

    fn reader(&self, key: &ProjectSessionKey) -> Result<&SessionCatalogReader, String> {
        self.readers
            .get(key.source_index)
            .and_then(Option::as_ref)
            .ok_or_else(|| {
                format!(
                    "Project source {} is unavailable in this catalog snapshot",
                    key.source_index
                )
            })
    }

    fn lookup(&self, key: &ProjectSessionKey) -> Result<Option<SessionCatalogEntry>, String> {
        let reader = self.reader(key)?;
        if !self.activate(reader) {
            return Err("Session catalog request cancelled".to_owned());
        }
        reader
            .lookup(&key.session_id)
            .map_err(|error| self.source_error(key.source_index, &error.to_string()))
    }

    fn source_order(&self, left: usize, right: usize) -> std::cmp::Ordering {
        self.sources[left]
            .workspace_root
            .cmp(&self.sources[right].workspace_root)
            .then_with(|| {
                self.sources[left]
                    .config_path
                    .cmp(&self.sources[right].config_path)
            })
            .then_with(|| left.cmp(&right))
    }

    fn row_order(
        &self,
        left_index: usize,
        left: &SessionCatalogEntry,
        right_index: usize,
        right: &SessionCatalogEntry,
    ) -> std::cmp::Ordering {
        right
            .last_activity_milliseconds()
            .cmp(&left.last_activity_milliseconds())
            .then_with(|| self.source_order(left_index, right_index))
            .then_with(|| left.session_id().as_str().cmp(right.session_id().as_str()))
    }

    fn matches(&self, index: usize, entry: &SessionCatalogEntry, query: &str) -> bool {
        project_session_matches(entry, &self.sources[index].workspace_root, query)
    }

    fn row(&self, index: usize, session: SessionCatalogEntry) -> ProjectRow {
        ProjectRow {
            key: ProjectSessionKey {
                source_index: index,
                session_id: session.session_id().clone(),
            },
            workspace_root: self.sources[index].workspace_root.clone(),
            session,
        }
    }

    fn page(
        &self,
        query: &str,
        position: ProjectPosition,
        issues: &[String],
    ) -> Option<Result<ProjectPage, String>> {
        let query = query.to_lowercase();
        let search = || -> Result<Option<ProjectPage>, String> {
            let preferred = match &position {
                ProjectPosition::First {
                    preferred: Some(key),
                } => self
                    .lookup(key)?
                    .filter(|entry| self.matches(key.source_index, entry, &query))
                    .map(|entry| (key.clone(), entry)),
                _ => None,
            };
            if !current(self.shared, self.sequence) {
                return Ok(None);
            }
            if let Some((key, entry)) = preferred {
                let anchor = (key.source_index, &entry);
                let Some(before) = self.matching_entries(
                    Some(anchor),
                    SessionCatalogDirection::Backward,
                    1,
                    &query,
                )?
                else {
                    return Ok(None);
                };
                let Some(mut after) = self.matching_entries(
                    Some(anchor),
                    SessionCatalogDirection::Forward,
                    MATCHING_PAGE,
                    &query,
                )?
                else {
                    return Ok(None);
                };
                let has_next = after.len() == MATCHING_PAGE;
                after.truncate(MATCHING_PAGE - 1);
                let mut entries = vec![self.row(key.source_index, entry)];
                entries.extend(after);
                return Ok(Some(ProjectPage {
                    entries,
                    selected: 0,
                    has_previous: !before.is_empty(),
                    has_next,
                    issues: issues.to_vec(),
                }));
            }
            let (key, direction, other_side) = match position {
                ProjectPosition::First { .. } => (None, SessionCatalogDirection::Forward, false),
                ProjectPosition::Next(key) => (Some(key), SessionCatalogDirection::Forward, true),
                ProjectPosition::Previous(key) => {
                    (Some(key), SessionCatalogDirection::Backward, true)
                }
                ProjectPosition::Last => (None, SessionCatalogDirection::Backward, false),
            };
            let anchor = match key {
                Some(key) => {
                    let entry = self.lookup(&key)?.ok_or_else(|| {
                        format!(
                            "Session {} is unavailable in this catalog snapshot",
                            key.session_id.as_str()
                        )
                    })?;
                    Some((key.source_index, entry))
                }
                None => None,
            };
            let Some(mut entries) = self.matching_entries(
                anchor.as_ref().map(|(index, entry)| (*index, entry)),
                direction,
                MATCHING_PAGE + 1,
                &query,
            )?
            else {
                return Ok(None);
            };
            let more = entries.len() > MATCHING_PAGE;
            entries.truncate(MATCHING_PAGE);
            let backward = direction == SessionCatalogDirection::Backward;
            if backward {
                entries.reverse();
            }
            let selected = if backward {
                entries.len().saturating_sub(1)
            } else {
                0
            };
            Ok(Some(ProjectPage {
                entries,
                selected,
                has_previous: if backward { more } else { other_side },
                has_next: if backward { other_side } else { more },
                issues: issues.to_vec(),
            }))
        };
        match search() {
            Ok(Some(page)) => Some(Ok(page)),
            Ok(None) => None,
            Err(error) if current(self.shared, self.sequence) => Some(Err(error)),
            Err(_) => None,
        }
    }

    fn matching_entries(
        &self,
        anchor: Option<(usize, &SessionCatalogEntry)>,
        direction: SessionCatalogDirection,
        limit: usize,
        query: &str,
    ) -> Result<Option<Vec<ProjectRow>>, String> {
        let mut buffers = Vec::with_capacity(self.readers.len());
        for (index, reader) in self.readers.iter().enumerate() {
            let Some(reader) = reader else {
                continue;
            };
            if !self.activate(reader) {
                return Ok(None);
            }
            let page = match anchor {
                None => reader.page(None, direction, CANDIDATE_BATCH),
                Some((anchor_index, entry)) if anchor_index == index => reader.page(
                    Some(&SessionCatalogCursor::from_entry(entry)),
                    direction,
                    CANDIDATE_BATCH,
                ),
                Some((anchor_index, entry)) => {
                    let order = self.source_order(index, anchor_index);
                    let inclusive = match direction {
                        SessionCatalogDirection::Forward => order.is_gt(),
                        SessionCatalogDirection::Backward => order.is_lt(),
                    };
                    reader.page_at_activity_edge(
                        entry.last_activity_milliseconds(),
                        inclusive,
                        direction,
                        CANDIDATE_BATCH,
                    )
                }
            }
            .map_err(|error| self.source_error(index, &error.to_string()))?;
            let cursor = page.entries.last().map(SessionCatalogCursor::from_entry);
            buffers.push(ProjectBuffer {
                source_index: index,
                entries: page.entries.into(),
                cursor,
                has_more: page.has_more,
            });
        }
        let mut matches = Vec::with_capacity(limit);
        loop {
            if !current(self.shared, self.sequence) {
                return Ok(None);
            }
            let mut chosen: Option<usize> = None;
            for (index, buffer) in buffers.iter().enumerate() {
                let Some(entry) = buffer.entries.front() else {
                    continue;
                };
                if let Some(previous) = chosen {
                    let other = &buffers[previous];
                    let ordering = self.row_order(
                        buffer.source_index,
                        entry,
                        other.source_index,
                        other.entries.front().expect("nonempty buffer"),
                    );
                    if (direction == SessionCatalogDirection::Forward && ordering.is_lt())
                        || (direction == SessionCatalogDirection::Backward && ordering.is_gt())
                    {
                        chosen = Some(index);
                    }
                } else {
                    chosen = Some(index);
                }
            }
            let Some(chosen) = chosen else {
                return Ok(Some(matches));
            };
            let buffer = &mut buffers[chosen];
            let entry = buffer.entries.pop_front().expect("nonempty buffer");
            if self.matches(buffer.source_index, &entry, query) {
                matches.push(self.row(buffer.source_index, entry));
                if matches.len() == limit {
                    return Ok(Some(matches));
                }
            }
            if buffer.entries.is_empty() && buffer.has_more {
                let reader = self.readers[buffer.source_index]
                    .as_ref()
                    .expect("valid source");
                if !self.activate(reader) {
                    return Ok(None);
                }
                let page = reader
                    .page(buffer.cursor.as_ref(), direction, CANDIDATE_BATCH)
                    .map_err(|error| self.source_error(buffer.source_index, &error.to_string()))?;
                buffer.cursor = page.entries.last().map(SessionCatalogCursor::from_entry);
                buffer.entries = page.entries.into();
                buffer.has_more = page.has_more;
            }
        }
    }
}

fn publish_completion(shared: &Shared, sequence: u64, completion: CatalogCompletion) {
    let mut slot = shared.slot.lock().expect("session catalog lock poisoned");
    if !slot.stopped && slot.sequence == sequence {
        // Replacing a completed result never waits for the UI.
        slot.completed = Some((sequence, completion));
        shared.changed.notify_all();
    }
}

fn current(shared: &Shared, sequence: u64) -> bool {
    let slot = shared.slot.lock().expect("session catalog lock poisoned");
    !slot.stopped && slot.sequence == sequence
}

fn search_page(
    reader: &SessionCatalogReader,
    shared: &Shared,
    sequence: u64,
    query: &str,
    position: CatalogPosition,
) -> Option<Result<MatchingPage, String>> {
    let query = query.to_lowercase();
    let search_context = SearchContext {
        reader,
        shared,
        sequence,
        query: &query,
    };
    let search = || -> Result<Option<MatchingPage>, String> {
        let preferred = match &position {
            CatalogPosition::First {
                preferred: Some(id),
            } => reader
                .lookup(id)
                .map_err(|error| error.to_string())?
                .filter(|entry| catalog_session_matches(entry, &query)),
            _ => None,
        };
        if !current(shared, sequence) {
            return Ok(None);
        }
        if let Some(entry) = preferred {
            let anchor = SessionCatalogCursor::from_entry(&entry);
            let Some(mut before) = search_context.matching_entries(
                Some(anchor.clone()),
                SessionCatalogDirection::Backward,
                if query.is_empty() { MATCHING_PAGE } else { 1 },
            )?
            else {
                return Ok(None);
            };
            let Some(mut after) = search_context.matching_entries(
                Some(anchor),
                SessionCatalogDirection::Forward,
                MATCHING_PAGE,
            )?
            else {
                return Ok(None);
            };
            // Keep the selection near the middle and fill unused space at either edge.
            // A sparse filter only probes for one earlier match to avoid scanning farther.
            let selected = if query.is_empty() {
                let unused = (MATCHING_PAGE - 1).saturating_sub(after.len());
                before.len().min((MATCHING_PAGE / 2).max(unused))
            } else {
                0
            };
            let has_previous = before.len() > selected;
            before.truncate(selected);
            before.reverse();
            let remaining = MATCHING_PAGE - selected - 1;
            let has_next = after.len() > remaining;
            after.truncate(remaining);
            before.push(entry);
            before.extend(after);
            return Ok(Some(MatchingPage {
                entries: before,
                selected,
                has_previous,
                has_next,
            }));
        }

        let (id, direction, other_side) = match position {
            CatalogPosition::First { .. } => (None, SessionCatalogDirection::Forward, false),
            CatalogPosition::Next(id) => (Some(id), SessionCatalogDirection::Forward, true),
            CatalogPosition::Previous(id) => (Some(id), SessionCatalogDirection::Backward, true),
            CatalogPosition::Last => (None, SessionCatalogDirection::Backward, false),
        };
        let cursor = match id {
            Some(id) => Some(SessionCatalogCursor::from_entry(
                &reader
                    .lookup(&id)
                    .map_err(|error| error.to_string())?
                    .ok_or_else(|| {
                        format!(
                            "Session {} is unavailable in this catalog snapshot",
                            id.as_str()
                        )
                    })?,
            )),
            None => None,
        };
        let Some(mut entries) =
            search_context.matching_entries(cursor, direction, MATCHING_PAGE + 1)?
        else {
            return Ok(None);
        };
        let more = entries.len() > MATCHING_PAGE;
        entries.truncate(MATCHING_PAGE);
        let backward = direction == SessionCatalogDirection::Backward;
        if backward {
            entries.reverse();
        }
        let selected = if backward {
            entries.len().saturating_sub(1)
        } else {
            0
        };
        Ok(Some(MatchingPage {
            entries,
            selected,
            has_previous: if backward { more } else { other_side },
            has_next: if backward { other_side } else { more },
        }))
    };
    match search() {
        Ok(Some(page)) => Some(Ok(page)),
        Ok(None) => None,
        Err(error) if current(shared, sequence) => Some(Err(error)),
        Err(_) => None,
    }
}

struct SearchContext<'a> {
    reader: &'a SessionCatalogReader,
    shared: &'a Shared,
    sequence: u64,
    query: &'a str,
}

impl SearchContext<'_> {
    fn matching_entries(
        &self,
        mut cursor: Option<SessionCatalogCursor>,
        direction: SessionCatalogDirection,
        limit: usize,
    ) -> Result<Option<Vec<SessionCatalogEntry>>, String> {
        let mut matches = Vec::with_capacity(limit);
        loop {
            if !current(self.shared, self.sequence) {
                return Ok(None);
            }
            if self.query.is_empty() {
                return self
                    .reader
                    .page(cursor.as_ref(), direction, limit)
                    .map(|page| Some(page.entries))
                    .map_err(|error| error.to_string());
            }
            let page = self
                .reader
                .page(cursor.as_ref(), direction, CANDIDATE_BATCH)
                .map_err(|error| error.to_string())?;
            for entry in &page.entries {
                if catalog_session_matches(entry, self.query) {
                    matches.push(entry.clone());
                    if matches.len() == limit {
                        return Ok(Some(matches));
                    }
                }
            }
            if !page.has_more {
                return Ok(Some(matches));
            }
            cursor = page.entries.last().map(SessionCatalogCursor::from_entry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_storage::SqliteRuntimeJournal;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn superseded_completion_is_discarded_after_the_new_request() {
        let shared = Arc::new(Shared::default());
        shared.slot.lock().unwrap().sequence = 1;
        let mut controller = SessionCatalogController {
            shared: Arc::clone(&shared),
            worker: None,
        };
        let (ready_tx, ready_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);
        let worker_shared = Arc::clone(&shared);
        let worker = thread::spawn(move || {
            ready_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            publish_completion(
                &worker_shared,
                1,
                CatalogCompletion::Page(Err("old".into())),
            );
        });
        ready_rx.recv().unwrap();
        controller.page("new".into(), CatalogPosition::First { preferred: None });
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(shared.slot.lock().unwrap().completed.is_none());
        publish_completion(&shared, 2, CatalogCompletion::Page(Err("new".into())));
        let mut slot = shared.slot.lock().unwrap();
        assert!(
            matches!(slot.completed.take(), Some((2, CatalogCompletion::Page(Err(error)))) if error == "new")
        );
        drop(slot);
        controller.cancel_pending();
        publish_completion(&shared, 2, CatalogCompletion::Page(Err("cancelled".into())));
        assert!(controller.take_completed().is_none());
    }

    #[test]
    fn closing_with_an_unconsumed_completion_releases_the_worker() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("catalog.db");
        let id = SessionId::new("current").unwrap();
        drop(SqliteRuntimeJournal::create(&path, id.clone()).unwrap());
        let controller = SessionCatalogController::open(&path, id).unwrap();
        {
            let mut slot = controller.shared.slot.lock().unwrap();
            while slot.completed.is_none() {
                let (next, timeout) = controller
                    .shared
                    .changed
                    .wait_timeout(slot, Duration::from_secs(30))
                    .unwrap();
                slot = next;
                assert!(!timeout.timed_out(), "catalog worker did not finish");
            }
        }
        let (done_tx, done_rx) = mpsc::sync_channel(0);
        let join = thread::spawn(move || {
            drop(controller);
            done_tx.send(()).unwrap();
        });
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("catalog worker did not stop");
        join.join().unwrap();
    }
}
