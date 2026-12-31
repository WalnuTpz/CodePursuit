use crate::owner::OwnerEvent;
use crate::{
    BackgroundTaskView, ChangeFile, ChangeListing, ChangePatch, ChangeScope, ProductView,
    RecordedVerification,
};
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use std::io;
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::thread;

use super::TuiInput;

#[derive(Debug)]
pub(super) enum WorkerEvent {
    Listing {
        generation: u64,
        result: io::Result<ChangeListing>,
    },
    Patch {
        generation: u64,
        result: io::Result<ChangePatch>,
    },
}

#[derive(Clone)]
pub(super) struct ChangesSnapshot {
    pub(super) workspace_id: codepursuit_protocol::WorkspaceId,
    pub(super) scope: ChangeScope,
    pub(super) managed_mode: bool,
    pub(super) listing: Option<Arc<ChangeListing>>,
    pub(super) query: String,
    pub(super) filter_editing: bool,
    pub(super) matching_files: Arc<Vec<usize>>,
    pub(super) selected: usize,
    pub(super) list_scroll: usize,
    pub(super) patch: Option<Arc<ChangePatch>>,
    pub(super) patch_scroll: usize,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
    pub(super) verifications: Arc<Vec<RecordedVerification>>,
}

struct ChangesBrowser {
    workspace_id: codepursuit_protocol::WorkspaceId,
    scope: ChangeScope,
    listing: Option<Arc<ChangeListing>>,
    query: String,
    filter_editing: bool,
    matching_files: Arc<Vec<usize>>,
    restore_path: Option<String>,
    selected: usize,
    list_scroll: usize,
    patch: Option<Arc<ChangePatch>>,
    managed_patch: Option<Arc<ChangePatch>>,
    patch_scroll: usize,
    managed_mode: bool,
    loading: bool,
    error: Option<String>,
}

impl ChangesBrowser {
    fn active_patch(&self) -> Option<&Arc<ChangePatch>> {
        if self.managed_mode {
            self.managed_patch.as_ref()
        } else {
            self.patch.as_ref()
        }
    }

    fn selected_index(&self) -> Option<usize> {
        self.matching_files.get(self.selected).copied()
    }

    fn selected_file(&self) -> Option<&ChangeFile> {
        Some(&self.listing.as_ref()?.files[self.selected_index()?])
    }

    fn filter(&mut self, preferred_path: Option<&str>) {
        let Some(listing) = &self.listing else { return };
        let query = self.query.to_lowercase();
        self.matching_files = Arc::new(
            listing
                .files
                .iter()
                .enumerate()
                .filter_map(|(index, file)| {
                    file.path.to_lowercase().contains(&query).then_some(index)
                })
                .collect(),
        );
        self.selected = self
            .matching_files
            .iter()
            .position(|index| Some(listing.files[*index].path.as_str()) == preferred_path)
            .unwrap_or(0);
        self.list_scroll = self.selected;
    }
}

#[derive(Default)]
pub(super) struct ChangesState {
    browser: Option<ChangesBrowser>,
    worker: Option<ProcessCancellation>,
    generation: u64,
    verification_cursor: Option<VerificationCursor>,
    verifications: Arc<Vec<RecordedVerification>>,
}

struct VerificationCursor {
    session_id: codepursuit_protocol::SessionId,
    cursor: u64,
    task_count: usize,
    active_processes: Vec<BackgroundTaskView>,
}

impl VerificationCursor {
    fn from_view(view: &ProductView) -> Self {
        Self {
            session_id: view.session_id.clone(),
            cursor: view.cursor.0,
            task_count: view.background_tasks.len(),
            active_processes: view
                .background_tasks
                .iter()
                .filter(|task| {
                    task.kind == "process"
                        && matches!(
                            task.state.as_str(),
                            "starting" | "running" | "stop_requested"
                        )
                })
                .cloned()
                .collect(),
        }
    }

    fn matches(&self, view: &ProductView) -> bool {
        self.session_id == view.session_id
            && self.cursor == view.cursor.0
            && self.task_count == view.background_tasks.len()
            && self.active_processes.iter().all(|previous| {
                view.background_tasks
                    .binary_search_by(|task| task.task_id.cmp(&previous.task_id))
                    .ok()
                    .is_some_and(|index| view.background_tasks[index] == *previous)
            })
    }
}

impl ChangesState {
    pub(super) fn open(
        &mut self,
        scope: ChangeScope,
        workspace: Arc<ManagedWorkspace>,
        sender: &SyncSender<OwnerEvent<TuiInput>>,
    ) {
        self.cancel_worker();
        self.generation = self.generation.wrapping_add(1);
        let (query, restore_path) = self
            .browser
            .as_ref()
            .map(|browser| {
                (
                    browser.query.clone(),
                    browser
                        .selected_file()
                        .map(|file| file.path.clone())
                        .or_else(|| browser.restore_path.clone()),
                )
            })
            .unwrap_or_default();
        self.browser = Some(ChangesBrowser {
            workspace_id: workspace.binding().workspace_id().clone(),
            scope: scope.clone(),
            listing: None,
            query,
            filter_editing: false,
            matching_files: Arc::default(),
            restore_path,
            selected: 0,
            list_scroll: 0,
            patch: None,
            managed_patch: None,
            patch_scroll: 0,
            managed_mode: false,
            loading: true,
            error: None,
        });
        self.worker = Some(spawn_listing(
            workspace,
            scope,
            self.generation,
            sender.clone(),
        ));
    }

    pub(super) fn close(&mut self) {
        self.cancel_worker();
        self.browser = None;
    }

    pub(super) fn is_open(&self) -> bool {
        self.browser.is_some()
    }

    pub(super) fn workspace_id(&self) -> Option<&codepursuit_protocol::WorkspaceId> {
        self.browser.as_ref().map(|browser| &browser.workspace_id)
    }

    pub(super) fn selected_path(&self) -> Option<&str> {
        self.browser
            .as_ref()?
            .selected_file()
            .map(|file| file.path.as_str())
    }

    pub(super) fn showing_managed(&self) -> bool {
        self.browser
            .as_ref()
            .is_some_and(|browser| browser.managed_mode)
    }

    pub(super) fn show_managed(&mut self, patch: ChangePatch) {
        let Some(browser) = self.browser.as_mut() else {
            return;
        };
        browser.managed_mode = true;
        browser.managed_patch = Some(Arc::new(patch));
        browser.patch_scroll = 0;
        browser.loading = false;
        browser.error = None;
    }

    pub(super) fn show_git(
        &mut self,
        workspace: Arc<ManagedWorkspace>,
        sender: &SyncSender<OwnerEvent<TuiInput>>,
    ) {
        let Some(browser) = self.browser.as_mut() else {
            return;
        };
        browser.managed_mode = false;
        browser.managed_patch = None;
        browser.patch_scroll = 0;
        if browser.patch.is_none() {
            self.start_patch(workspace, sender);
        }
    }

    pub(super) fn refresh(
        &mut self,
        workspace: Arc<ManagedWorkspace>,
        sender: &SyncSender<OwnerEvent<TuiInput>>,
    ) {
        let Some(scope) = self.browser.as_ref().map(|browser| browser.scope.clone()) else {
            return;
        };
        self.open(scope, workspace, sender);
    }

    pub(super) fn filter_key(
        &mut self,
        key: KeyEvent,
        workspace: Arc<ManagedWorkspace>,
        sender: &SyncSender<OwnerEvent<TuiInput>>,
    ) -> bool {
        let Some(browser) = self.browser.as_mut() else {
            return false;
        };
        let changed = if key.modifiers.contains(KeyModifiers::CONTROL) {
            if key.code != KeyCode::Char('u') || !browser.filter_editing {
                return false;
            }
            browser.query.clear();
            true
        } else if key.modifiers.contains(KeyModifiers::ALT) {
            return false;
        } else {
            match key.code {
                KeyCode::Esc if browser.filter_editing || !browser.query.is_empty() => {
                    browser.query.clear();
                    browser.filter_editing = false;
                    true
                }
                KeyCode::Char('/') if !browser.filter_editing => {
                    browser.filter_editing = true;
                    false
                }
                KeyCode::Enter if browser.filter_editing => {
                    browser.filter_editing = false;
                    false
                }
                KeyCode::Char(character) if browser.filter_editing && !character.is_control() => {
                    browser.query.push(character);
                    true
                }
                KeyCode::Backspace if browser.filter_editing => {
                    browser.query.truncate(super::previous_boundary(
                        &browser.query,
                        browser.query.len(),
                    ));
                    true
                }
                _ => return false,
            }
        };
        if changed {
            self.apply_filter(workspace, sender);
        }
        true
    }

    pub(super) fn paste(
        &mut self,
        text: &str,
        workspace: Arc<ManagedWorkspace>,
        sender: &SyncSender<OwnerEvent<TuiInput>>,
    ) {
        let Some(browser) = self.browser.as_mut() else {
            return;
        };
        if !browser.filter_editing {
            return;
        }
        browser
            .query
            .extend(text.chars().filter(|character| !character.is_control()));
        self.apply_filter(workspace, sender);
    }

    fn apply_filter(
        &mut self,
        workspace: Arc<ManagedWorkspace>,
        sender: &SyncSender<OwnerEvent<TuiInput>>,
    ) {
        let Some(browser) = self.browser.as_mut() else {
            return;
        };
        // While the listing worker runs, only edit the query. Its result will
        // apply the latest text before starting any diff request.
        if browser.listing.is_none() {
            return;
        }
        let previous = browser.selected_index();
        let path = browser.selected_file().map(|file| file.path.clone());
        browser.filter(path.as_deref());
        if browser.selected_index() != previous {
            self.start_patch(workspace, sender);
        }
    }

    /// Only a newly accepted Git patch should move the viewport to its first edit.
    pub(super) fn handle_event(
        &mut self,
        event: WorkerEvent,
        workspace: Arc<ManagedWorkspace>,
        sender: &SyncSender<OwnerEvent<TuiInput>>,
    ) -> bool {
        let (generation, is_listing) = match &event {
            WorkerEvent::Listing { generation, .. } => (*generation, true),
            WorkerEvent::Patch { generation, .. } => (*generation, false),
        };
        if generation != self.generation {
            return false;
        }
        self.worker = None;
        let load_first = {
            let Some(browser) = self.browser.as_mut() else {
                return false;
            };
            match event {
                WorkerEvent::Listing { result, .. } => match result {
                    Ok(listing) => {
                        browser.scope = listing.scope.clone();
                        browser.listing = Some(Arc::new(listing));
                        let preferred_path = browser.restore_path.take();
                        browser.filter(preferred_path.as_deref());
                        browser.patch = None;
                        browser.patch_scroll = 0;
                        browser.loading = false;
                        browser.error = None;
                    }
                    Err(error) => {
                        browser.listing = None;
                        browser.patch = None;
                        browser.loading = false;
                        browser.error = Some(error.to_string());
                    }
                },
                WorkerEvent::Patch { result, .. } => {
                    if !browser.managed_mode {
                        browser.patch_scroll = 0;
                        browser.loading = false;
                        match result {
                            Ok(patch) => {
                                browser.patch = Some(Arc::new(patch));
                                browser.error = None;
                                return true;
                            }
                            Err(error) => {
                                browser.patch = None;
                                browser.error = Some(error.to_string());
                            }
                        }
                    }
                }
            }
            is_listing && !browser.matching_files.is_empty()
        };
        if load_first {
            self.start_patch(workspace, sender);
        }
        false
    }

    pub(super) fn selected_up(
        &mut self,
        workspace: Arc<ManagedWorkspace>,
        sender: &SyncSender<OwnerEvent<TuiInput>>,
        direction: isize,
    ) {
        {
            let Some(browser) = self.browser.as_mut() else {
                return;
            };
            if browser.matching_files.is_empty() {
                return;
            }
            let selected = browser
                .selected
                .saturating_add_signed(direction)
                .min(browser.matching_files.len() - 1);
            if selected == browser.selected {
                return;
            }
            browser.selected = selected;
            browser.list_scroll = browser.selected;
        }
        self.start_patch(workspace, sender);
    }

    pub(super) fn first(
        &mut self,
        workspace: Arc<ManagedWorkspace>,
        sender: &SyncSender<OwnerEvent<TuiInput>>,
    ) {
        {
            let Some(browser) = self.browser.as_mut() else {
                return;
            };
            let changed = browser.selected_index().is_some() && browser.selected != 0;
            if !changed {
                return;
            }
            browser.selected = 0;
            browser.list_scroll = 0;
        }
        self.start_patch(workspace, sender);
    }

    pub(super) fn last(
        &mut self,
        workspace: Arc<ManagedWorkspace>,
        sender: &SyncSender<OwnerEvent<TuiInput>>,
    ) {
        {
            let Some(browser) = self.browser.as_mut() else {
                return;
            };
            let Some(last) = browser.matching_files.len().checked_sub(1) else {
                return;
            };
            if browser.selected == last {
                browser.list_scroll = last;
                return;
            }
            browser.selected = last;
            browser.list_scroll = last;
        }
        self.start_patch(workspace, sender);
    }

    pub(super) fn patch_page_step(&self, body: Rect) -> usize {
        let filter_editing = self
            .browser
            .as_ref()
            .is_some_and(|browser| browser.filter_editing);
        let area = super::render::changes_patch_area(body, filter_editing);
        super::render::patch_page_step(area)
    }

    pub(super) fn scroll_patch(&mut self, down: bool, amount: usize, body: Rect) {
        let Some(browser) = self.browser.as_mut() else {
            return;
        };
        let area = super::render::changes_patch_area(body, browser.filter_editing);
        let limit = browser
            .active_patch()
            .map_or(0, |patch| super::render::patch_scroll_limit(patch, area));
        let current = browser.patch_scroll.min(limit);
        if down {
            browser.patch_scroll = current.saturating_add(amount).min(limit);
        } else {
            browser.patch_scroll = current.saturating_sub(amount);
        }
    }

    pub(super) fn clamp_patch_scroll(&mut self, body: Rect) {
        let Some(browser) = self.browser.as_mut() else {
            return;
        };
        let area = super::render::changes_patch_area(body, browser.filter_editing);
        let limit = browser
            .active_patch()
            .map_or(0, |patch| super::render::patch_scroll_limit(patch, area));
        browser.patch_scroll = browser.patch_scroll.min(limit);
    }

    pub(super) fn reflow_patch_scroll(&mut self, old_body: Rect, new_body: Rect) {
        let Some(browser) = self.browser.as_mut() else {
            return;
        };
        let old_area = super::render::changes_patch_area(old_body, browser.filter_editing);
        let new_area = super::render::changes_patch_area(new_body, browser.filter_editing);
        browser.patch_scroll = browser.active_patch().map_or(0, |patch| {
            super::render::reflow_patch_scroll(patch, browser.patch_scroll, old_area, new_area)
        });
    }

    pub(super) fn verifications(&self) -> &[RecordedVerification] {
        self.verifications.as_slice()
    }

    pub(super) fn verification_details(&self, view: &ProductView) -> Vec<String> {
        use crate::terminal_text::single_line_terminal_text;

        // A tool call ID can recur in another attempt. Only attach unambiguous diagnostics.
        let mut tools = std::collections::HashMap::new();
        for item in &view.items {
            if let crate::ProductViewContent::Tool(tool) = &item.content {
                tools
                    .entry((&tool.turn_id, &tool.tool_call_id))
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(tool.as_ref()));
            }
        }
        let mut lines = Vec::new();
        for check in self.verifications.iter().rev() {
            lines.push(check.check_heading());
            let (roots, cwd) = crate::changes::verification_location_labels(check);
            lines.push(single_line_terminal_text(&cwd));
            lines.push(single_line_terminal_text(&roots));
            if let Some(background) = &check.background {
                let id = background
                    .task_id
                    .as_deref()
                    .map_or_else(|| "not created".to_owned(), single_line_terminal_text);
                lines.push(format!(
                    "Task {id} · {}",
                    single_line_terminal_text(&background.state)
                ));
            } else if check.conclusion == "failed"
                && let Some(Some(tool)) = tools.get(&(&check.turn_id, &check.tool_call_id))
            {
                lines.extend(crate::tool_output::preview(tool));
            }
            if let Some(edit) = &check.subsequent_edit {
                lines.push(edit.label());
            }
            if let Some(edit) = &check.uncertain_edit {
                lines.push(edit.uncertain_label());
            }
            if let Some(baseline) = &check.file_baseline {
                if let Some(issue) = &baseline.observation_issue {
                    lines.push(single_line_terminal_text(issue));
                }
                for file in &baseline.files {
                    lines.push(format!(
                        "Baseline: {}:{} · {}",
                        single_line_terminal_text(file.workspace_id.as_str()),
                        single_line_terminal_text(&file.path),
                        match file.before_vs_after() {
                            crate::VerificationFileVersionRelation::Same => "same before and after",
                            crate::VerificationFileVersionRelation::Different =>
                                "changed during check",
                            crate::VerificationFileVersionRelation::Unavailable =>
                                "comparison unavailable",
                        }
                    ));
                }
                lines.push(format!(
                    "  attempt={}  effect={}",
                    single_line_terminal_text(baseline.attempt_id.as_str()),
                    single_line_terminal_text(baseline.effect_id.as_str())
                ));
            } else {
                lines.push("No file baseline.".into());
            }
            lines.push(String::new());
        }
        lines
    }

    pub(super) fn sync_verifications(&mut self, view: &ProductView) {
        if self
            .verification_cursor
            .as_ref()
            .is_none_or(|cursor| !cursor.matches(view))
        {
            // Task settlement is durable without advancing the ledger cursor.
            // Only active process tasks can change; ProductView sorts tasks by ID.
            self.verifications = Arc::new(crate::recorded_verifications(view));
            self.verification_cursor = Some(VerificationCursor::from_view(view));
        }
    }

    pub(super) fn snapshot(&self) -> Option<ChangesSnapshot> {
        let browser = self.browser.as_ref()?;
        Some(ChangesSnapshot {
            workspace_id: browser.workspace_id.clone(),
            scope: browser.scope.clone(),
            managed_mode: browser.managed_mode,
            listing: browser.listing.clone(),
            query: browser.query.clone(),
            filter_editing: browser.filter_editing,
            matching_files: Arc::clone(&browser.matching_files),
            selected: browser.selected,
            list_scroll: browser.list_scroll,
            patch: browser.active_patch().cloned(),
            patch_scroll: browser.patch_scroll,
            loading: browser.loading,
            error: browser.error.clone(),
            verifications: Arc::clone(&self.verifications),
        })
    }

    fn start_patch(
        &mut self,
        workspace: Arc<ManagedWorkspace>,
        sender: &SyncSender<OwnerEvent<TuiInput>>,
    ) {
        self.cancel_worker();
        self.generation = self.generation.wrapping_add(1);
        if let Some(browser) = self.browser.as_mut() {
            browser.managed_mode = false;
            browser.managed_patch = None;
            browser.patch = None;
            browser.patch_scroll = 0;
            browser.loading = false;
            browser.error = None;
        }
        let Some((listing, file)) = self.browser.as_ref().and_then(|browser| {
            browser.listing.as_ref().and_then(|listing| {
                browser
                    .selected_index()
                    .map(|index| (listing.clone(), listing.files[index].clone()))
            })
        }) else {
            return;
        };
        if let Some(browser) = self.browser.as_mut() {
            browser.loading = true;
            browser.error = None;
        }
        self.worker = Some(spawn_patch(
            workspace,
            listing,
            file,
            self.generation,
            sender.clone(),
        ));
    }

    fn cancel_worker(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.cancel();
        }
    }
}

impl Drop for ChangesState {
    fn drop(&mut self) {
        self.cancel_worker();
    }
}

fn spawn_listing(
    workspace: Arc<ManagedWorkspace>,
    scope: ChangeScope,
    generation: u64,
    sender: SyncSender<OwnerEvent<TuiInput>>,
) -> ProcessCancellation {
    let cancellation = ProcessCancellation::default();
    let worker_cancellation = cancellation.clone();
    thread::spawn(move || {
        let result =
            crate::list_workspace_changes(workspace.as_ref(), &scope, &worker_cancellation);
        let _ = sender.send(OwnerEvent::Input(TuiInput::Changes(WorkerEvent::Listing {
            generation,
            result,
        })));
    });
    cancellation
}

fn spawn_patch(
    workspace: Arc<ManagedWorkspace>,
    listing: Arc<ChangeListing>,
    file: ChangeFile,
    generation: u64,
    sender: SyncSender<OwnerEvent<TuiInput>>,
) -> ProcessCancellation {
    let cancellation = ProcessCancellation::default();
    let worker_cancellation = cancellation.clone();
    thread::spawn(move || {
        let result =
            crate::read_workspace_change(workspace.as_ref(), &listing, &file, &worker_cancellation);
        let _ = sender.send(OwnerEvent::Input(TuiInput::Changes(WorkerEvent::Patch {
            generation,
            result,
        })));
    });
    cancellation
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_protocol::WorkspaceId;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn workspace() -> Arc<ManagedWorkspace> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-tui-changes-worker-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let workspace = Arc::new(
            ManagedWorkspace::open(&root, WorkspaceId::new("changes-worker-test").unwrap())
                .unwrap(),
        );
        fs::remove_dir(root).unwrap();
        workspace
    }

    fn browser() -> ChangesBrowser {
        ChangesBrowser {
            workspace_id: codepursuit_protocol::WorkspaceId::new("changes-worker-test").unwrap(),
            scope: ChangeScope::Worktree,
            listing: None,
            selected: 0,
            list_scroll: 0,
            patch: None,
            managed_patch: None,
            patch_scroll: 0,
            managed_mode: false,
            loading: true,
            error: None,
            query: String::new(),
            filter_editing: false,
            matching_files: Arc::default(),
            restore_path: None,
        }
    }

    #[test]
    fn verification_cache_refreshes_when_a_task_settles_at_the_same_cursor() {
        let session = codepursuit_protocol::SessionId::new("changes-task-cache").unwrap();
        let mut view = ProductView::new(
            &codepursuit_core::SessionState::new(session),
            &[],
            codepursuit_protocol::EventSequence(9),
        );
        let attempt = codepursuit_protocol::ModelAttemptId::new("changes-cache-attempt").unwrap();
        let effect = codepursuit_protocol::EffectId::new("changes-cache-effect").unwrap();
        view.items.push(crate::ProductViewItem {
            ledger_index: 1,
            updated_at: 2,
            content: crate::ProductViewContent::Tool(Box::new(crate::ToolView {
                turn_id: codepursuit_protocol::TurnId::new("changes-cache-turn").unwrap(),
                attempt_id: attempt.clone(),
                tool_call_id: codepursuit_protocol::ToolCallId::new("changes-cache-call").unwrap(),
                intent_digest: "changes-cache-intent".to_owned(),
                principal_kind: crate::ToolPrincipalKindView::Builtin,
                principal_id: codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
                operation: crate::VERIFICATION_RUN_OPERATION.to_owned(),
                arguments: serde_json::json!({
                    "argv": ["cargo", "test"],
                    "background": true,
                    "workspace_ids": ["root"],
                    "cwd_workspace_id": "root",
                    "cwd": null,
                })
                .to_string(),
                resources: Vec::new(),
                egress_destinations: Vec::new(),
                effects: vec![crate::ToolEffectView {
                    effect_id: effect.clone(),
                    recovery: crate::EffectRecoveryView::ManualRecovery,
                }],
                approval: None,
                state: crate::ToolViewState::Succeeded,
                outcome: Some(codepursuit_protocol::CanonicalToolOutcome::Effect(
                    codepursuit_protocol::EffectToolOutcome {
                        effect_id: effect.clone(),
                        outcome: codepursuit_protocol::EffectOutcome::Applied,
                        result: Some(
                            codepursuit_protocol::ToolResult::json(
                                serde_json::json!({
                                    "schema_version": 1,
                                    "operation": "verification.run",
                                    "task_id": "task-cache",
                                    "workspace_ids": ["root"],
                                    "cwd_workspace_id": "root",
                                    "cwd": ".",
                                    "state": "running",
                                    "ready": true,
                                    "sandbox": "strong",
                                    "filesystem": "workspace_read_write",
                                    "network": "denied",
                                    "timeout_ms": 120_000,
                                    "mutation_coverage": crate::UNMANAGED_PROCESS_MUTATION_COVERAGE,
                                })
                                .to_string(),
                                codepursuit_protocol::ToolResultSensitivity::Workspace,
                                codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
                            )
                            .unwrap(),
                        ),
                    },
                )),
            })),
        });
        let mut state = ChangesState {
            browser: Some(browser()),
            worker: None,
            generation: 0,
            verification_cursor: None,
            verifications: Arc::default(),
        };
        state.sync_verifications(&view);
        let empty = Arc::clone(&state.verifications);
        state.sync_verifications(&view);
        assert!(Arc::ptr_eq(&empty, &state.verifications));

        view.background_tasks.push(BackgroundTaskView {
            task_id: "task-cache".to_owned(),
            launch: Some(crate::BackgroundProcessLaunchView {
                attempt_id: attempt.as_str().to_owned(),
                effect_id: effect.as_str().to_owned(),
            }),
            state: "running".to_owned(),
            ready: true,
            kind: "process".to_owned(),
            program: "test".to_owned(),
            cwd: None,
            timeout_ms: 120_000,
            terminal_json: None,
            objective: None,
            child_session_id: None,
            model: None,
            effort: None,
        });
        state.sync_verifications(&view);
        let running = Arc::clone(&state.verifications);
        assert!(!Arc::ptr_eq(&empty, &running));
        assert_eq!(running[0].background.as_ref().unwrap().state, "running");
        assert!(running[0].conclusion.contains("no conclusion"));
        let running_snapshot = state.snapshot().unwrap();
        assert_eq!(
            running_snapshot.verifications[0]
                .background
                .as_ref()
                .unwrap()
                .state,
            "running"
        );
        state.sync_verifications(&view);
        assert!(Arc::ptr_eq(&running, &state.verifications));

        view.background_tasks[0].state = "exited".to_owned();
        view.background_tasks[0].terminal_json =
            Some(r#"{"state":"exited","exit_code":0}"#.to_owned());
        state.sync_verifications(&view);
        let settled = Arc::clone(&state.verifications);
        assert!(!Arc::ptr_eq(&running, &settled));
        assert_eq!(settled[0].conclusion, "passed");
        assert_eq!(settled[0].exit_code, Some(0));
        assert_eq!(
            settled[0].background.as_ref().unwrap().task_id.as_deref(),
            Some("task-cache")
        );
        assert_eq!(
            state.snapshot().unwrap().verifications[0].conclusion,
            "passed"
        );
        assert_eq!(
            running_snapshot.verifications[0]
                .background
                .as_ref()
                .unwrap()
                .state,
            "running"
        );
        state.sync_verifications(&view);
        assert!(Arc::ptr_eq(&settled, &state.verifications));
        assert_eq!(view.cursor.0, 9);

        // The Changes worker state survives switching Sessions.
        let other_session = codepursuit_protocol::SessionId::new("other-changes-session").unwrap();
        let mut other = ProductView::new(
            &codepursuit_core::SessionState::new(other_session),
            &[],
            codepursuit_protocol::EventSequence(9),
        );
        other.background_tasks = view.background_tasks.clone();
        state.sync_verifications(&other);
        assert!(state.verifications.is_empty());
    }

    #[test]
    fn managed_history_scroll_uses_its_own_patch_and_clamps_after_resize() {
        let git_patch = ChangePatch {
            text: "short Git diff\n".to_owned(),
            omitted_bytes: 0,
        };
        let history_patch = ChangePatch {
            text: (0..120)
                .map(|line| format!("Record {line}: managed history line\n"))
                .collect(),
            omitted_bytes: 0,
        };
        let narrow = Rect::new(0, 0, 60, 10);
        let wide = Rect::new(0, 0, 120, 40);
        let narrow_area = super::super::render::changes_patch_area(narrow, false);
        let wide_area = super::super::render::changes_patch_area(wide, false);
        let narrow_limit = super::super::render::patch_scroll_limit(&history_patch, narrow_area);
        let wide_limit = super::super::render::patch_scroll_limit(&history_patch, wide_area);
        assert!(narrow_limit > 0);
        assert!(narrow_limit > super::super::render::patch_scroll_limit(&git_patch, narrow_area));
        assert!(wide_limit < narrow_limit);

        let mut browser = browser();
        browser.patch = Some(Arc::new(git_patch));
        browser.managed_patch = Some(Arc::new(history_patch.clone()));
        browser.managed_mode = true;
        let mut state = ChangesState {
            browser: Some(browser),
            worker: None,
            generation: 0,
            verification_cursor: None,
            verifications: Arc::default(),
        };
        assert_eq!(
            state.snapshot().unwrap().patch.unwrap().text,
            history_patch.text
        );
        state.scroll_patch(true, usize::MAX, narrow);
        assert_eq!(state.browser.as_ref().unwrap().patch_scroll, narrow_limit);
        state.clamp_patch_scroll(wide);
        assert_eq!(state.browser.as_ref().unwrap().patch_scroll, wide_limit);
    }

    fn listing(paths: &[&str]) -> Arc<ChangeListing> {
        Arc::new(ChangeListing {
            workspace_id: codepursuit_protocol::WorkspaceId::new("changes-worker-test").unwrap(),
            scope: ChangeScope::Worktree,
            base_commit: None,
            head_commit: None,
            base_ref_commit: None,
            files: paths
                .iter()
                .map(|path| ChangeFile {
                    path: (*path).to_owned(),
                    status: "M".to_owned(),
                })
                .collect(),
        })
    }

    #[test]
    fn path_filter_preserves_file_identity_across_matches_and_reordered_listings() {
        let mut browser = browser();
        browser.listing = Some(listing(&["docs/guide.md", "src/main.rs", "src/界面.rs"]));
        browser.query = "SRC/".to_owned();
        browser.filter(Some("src/界面.rs"));
        assert_eq!(*browser.matching_files, [1, 2]);
        assert_eq!(browser.selected, 1);
        assert_eq!(browser.selected_index(), Some(2));
        assert_eq!(browser.selected_file().unwrap().path, "src/界面.rs");

        browser.listing = Some(listing(&["src/界面.rs", "src/new.rs", "src/main.rs"]));
        browser.filter(Some("src/界面.rs"));
        assert_eq!(browser.selected, 0);
        assert_eq!(browser.selected_index(), Some(0));
        browser.query = "界面".to_owned();
        browser.filter(Some("src/界面.rs"));
        assert_eq!(*browser.matching_files, [0]);
        browser.query = "not-present".to_owned();
        browser.filter(None);
        assert!(browser.matching_files.is_empty());
        assert!(browser.selected_file().is_none());
    }

    #[test]
    fn empty_filter_results_cancel_the_old_diff_and_ignore_its_late_response() {
        let mut browser = browser();
        browser.listing = Some(listing(&["main.rs"]));
        browser.filter(None);
        browser.patch = Some(Arc::new(ChangePatch {
            text: "old diff".to_owned(),
            omitted_bytes: 0,
        }));
        let cancellation = ProcessCancellation::default();
        let mut state = ChangesState {
            browser: Some(browser),
            worker: Some(cancellation.clone()),
            generation: 7,
            verification_cursor: None,
            verifications: Arc::default(),
        };
        let (sender, _receiver) = std::sync::mpsc::sync_channel(1);
        let workspace = workspace();
        assert!(state.filter_key(
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
            Arc::clone(&workspace),
            &sender
        ));
        state.paste("不存在\n", Arc::clone(&workspace), &sender);
        assert!(cancellation.is_cancelled());
        let snapshot = state.snapshot().unwrap();
        assert_eq!(snapshot.query, "不存在");
        assert!(snapshot.matching_files.is_empty());
        assert!(snapshot.patch.is_none());
        assert!(!snapshot.loading);
        state.handle_event(
            WorkerEvent::Patch {
                generation: 7,
                result: Ok(ChangePatch {
                    text: "stale diff".to_owned(),
                    omitted_bytes: 0,
                }),
            },
            workspace,
            &sender,
        );
        assert!(state.snapshot().unwrap().patch.is_none());
    }

    #[test]
    fn filter_editing_during_listing_preserves_the_worker_and_handles_graphemes() {
        let mut state = ChangesState {
            browser: Some(browser()),
            worker: None,
            generation: 0,
            verification_cursor: None,
            verifications: Arc::default(),
        };
        let cancellation = ProcessCancellation::default();
        state.worker = Some(cancellation.clone());
        let (sender, _receiver) = std::sync::mpsc::sync_channel(1);
        let workspace = workspace();
        state.filter_key(
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
            Arc::clone(&workspace),
            &sender,
        );
        state.paste("src/e\u{301}", Arc::clone(&workspace), &sender);
        state.filter_key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            Arc::clone(&workspace),
            &sender,
        );
        assert_eq!(state.snapshot().unwrap().query, "src/");
        state.filter_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            Arc::clone(&workspace),
            &sender,
        );
        assert!(!state.snapshot().unwrap().filter_editing);
        assert_eq!(state.snapshot().unwrap().query, "src/");
        state.paste("not the composer", Arc::clone(&workspace), &sender);
        assert_eq!(state.snapshot().unwrap().query, "src/");
        state.filter_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            Arc::clone(&workspace),
            &sender,
        );
        assert!(state.snapshot().unwrap().query.is_empty());
        assert!(!cancellation.is_cancelled());
        assert!(!state.filter_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            workspace,
            &sender
        ));
    }

    #[test]
    fn stale_worker_results_are_ignored_after_refresh_and_close() {
        let cancellation = ProcessCancellation::default();
        let mut state = ChangesState {
            browser: Some(browser()),
            worker: Some(cancellation.clone()),
            generation: 2,
            verification_cursor: None,
            verifications: Arc::new(Vec::new()),
        };
        let (sender, _receiver) = std::sync::mpsc::sync_channel(1);
        state.handle_event(
            WorkerEvent::Listing {
                generation: 1,
                result: Ok(ChangeListing {
                    workspace_id: codepursuit_protocol::WorkspaceId::new("changes-worker-test")
                        .unwrap(),
                    scope: ChangeScope::Worktree,
                    base_commit: None,
                    head_commit: None,
                    base_ref_commit: None,
                    files: vec![ChangeFile {
                        path: "stale.rs".to_owned(),
                        status: "M".to_owned(),
                    }],
                }),
            },
            workspace(),
            &sender,
        );
        assert!(state.browser.as_ref().unwrap().listing.is_none());
        state.close();
        assert!(cancellation.is_cancelled());
        state.handle_event(
            WorkerEvent::Listing {
                generation: 2,
                result: Err(io::Error::other("late result")),
            },
            workspace(),
            &sender,
        );
        assert!(!state.is_open());
    }

    #[test]
    fn patch_scroll_clamps_at_the_wrapped_end_and_reverses_after_resize() {
        let mut browser = browser();
        browser.patch = Some(Arc::new(ChangePatch {
            text: (0..160)
                .map(|line| format!("line {line}\n"))
                .collect::<String>(),
            omitted_bytes: 0,
        }));
        browser.loading = false;
        let mut state = ChangesState {
            browser: Some(browser),
            worker: None,
            generation: 0,
            verification_cursor: None,
            verifications: Arc::new(Vec::new()),
        };
        let compact = Rect::new(0, 0, 34, 20);
        let expanded = Rect::new(0, 0, 100, 40);
        let compact_layout = super::super::render::changes_layout(compact, &[]);
        let expanded_layout = super::super::render::changes_layout(expanded, &[]);
        let compact_step = state.patch_page_step(compact_layout.body);
        let compact_limit = super::super::render::patch_scroll_limit(
            state.browser.as_ref().unwrap().patch.as_deref().unwrap(),
            super::super::render::changes_patch_area(compact_layout.body, false),
        );
        for _ in 0..(compact_limit / compact_step + 3) {
            state.scroll_patch(true, compact_step, compact_layout.body);
        }
        assert_eq!(state.browser.as_ref().unwrap().patch_scroll, compact_limit);

        let expanded_limit = super::super::render::patch_scroll_limit(
            state.browser.as_ref().unwrap().patch.as_deref().unwrap(),
            super::super::render::changes_patch_area(expanded_layout.body, false),
        );
        assert!(expanded_limit < compact_limit);
        state.clamp_patch_scroll(expanded_layout.body);
        assert_eq!(state.browser.as_ref().unwrap().patch_scroll, expanded_limit);

        let expanded_step = state.patch_page_step(expanded_layout.body);
        state.scroll_patch(false, expanded_step, expanded_layout.body);
        assert_eq!(
            state.browser.as_ref().unwrap().patch_scroll,
            expanded_limit.saturating_sub(expanded_step)
        );
    }

    #[test]
    fn resize_preserves_history_line_through_the_changes_state() {
        let mut browser = browser();
        browser.patch = Some(Arc::new(ChangePatch {
            text: "short Git diff\n".to_owned(),
            omitted_bytes: 0,
        }));
        browser.managed_patch = Some(Arc::new(ChangePatch {
            text: (0..20)
                .map(|line| format!("+{line:03}{}\n", "x".repeat(120)))
                .collect::<String>()
                + "+target\n"
                + &"+later\n".repeat(100),
            omitted_bytes: 0,
        }));
        browser.managed_mode = true;
        browser.filter_editing = true;
        let mut state = ChangesState {
            browser: Some(browser),
            worker: None,
            generation: 0,
            verification_cursor: None,
            verifications: Arc::default(),
        };
        let old_body = super::super::render::changes_layout(Rect::new(0, 0, 80, 24), &[]).body;
        let new_body = super::super::render::changes_layout(Rect::new(0, 0, 200, 50), &[]).body;

        assert_eq!(state.patch_page_step(old_body), 15);
        state.scroll_patch(true, 40, old_body);
        assert_eq!(state.snapshot().unwrap().patch_scroll, 40);
        state.reflow_patch_scroll(old_body, new_body);
        assert_eq!(state.snapshot().unwrap().patch_scroll, 20);
        state.reflow_patch_scroll(new_body, old_body);
        assert_eq!(state.snapshot().unwrap().patch_scroll, 40);
    }

    #[test]
    fn scrolling_after_filter_edit_starts_at_the_visible_line() {
        let mut browser = browser();
        browser.patch = Some(Arc::new(ChangePatch {
            text: "+line\n".repeat(100),
            omitted_bytes: 0,
        }));
        browser.filter_editing = true;
        let mut state = ChangesState {
            browser: Some(browser),
            worker: None,
            generation: 0,
            verification_cursor: None,
            verifications: Arc::default(),
        };
        let body = super::super::render::changes_layout(Rect::new(0, 0, 80, 24), &[]).body;
        state.scroll_patch(true, usize::MAX, body);
        assert_eq!(state.snapshot().unwrap().patch_scroll, 85);

        let (sender, _receiver) = std::sync::mpsc::sync_channel(1);
        assert!(state.filter_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            workspace(),
            &sender,
        ));
        state.scroll_patch(false, 1, body);
        assert_eq!(state.snapshot().unwrap().patch_scroll, 83);
    }
}
