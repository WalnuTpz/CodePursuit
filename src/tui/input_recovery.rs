use super::*;
use crate::input::{DraftCommand, RecoveryEditSnapshot};
use crate::session::{EnqueueInputOutcome, InputAdmissionOutcome, InputCheckOutcome};
use codepursuit_core::InputConsumption;
use codepursuit_storage::{RecoveredInput, RecoveredInputState};

#[derive(Clone)]
pub(super) enum RecoveryPanel {
    List {
        selected: Option<String>,
        scroll: usize,
    },
    Edit(RecoveryEditor),
}

#[derive(Clone)]
pub(super) struct RecoveryEditor {
    pub(super) id: String,
    pub(super) base_version: u64,
    pub(super) edit_version: u64,
    pub(super) input: Arc<String>,
    pub(super) cursor: usize,
    pub(super) selection: Option<ComposerSelection>,
    pub(super) scroll: usize,
    pub(super) attachments: Vec<InputAttachmentSelection>,
    pub(super) attachment_line: Option<(String, usize)>,
}

impl RecoveryEditor {
    fn from_item(item: &RecoveredInput) -> Self {
        Self {
            id: item.recovery_id.clone(),
            base_version: item.version,
            edit_version: 0,
            input: Arc::new(item.input.clone()),
            cursor: item.input.len(),
            selection: None,
            scroll: usize::MAX,
            attachments: item.attachments.clone(),
            attachment_line: None,
        }
    }

    fn from_snapshot(edit: RecoveryEditSnapshot) -> Self {
        let cursor = edit.input.len();
        Self {
            id: edit.recovery_id,
            base_version: edit.base_version,
            edit_version: edit.edit_version,
            input: Arc::new(edit.input),
            cursor,
            selection: None,
            scroll: usize::MAX,
            attachments: edit.attachments,
            attachment_line: None,
        }
    }

    pub(super) fn snapshot(&self) -> RecoveryEditSnapshot {
        RecoveryEditSnapshot {
            recovery_id: self.id.clone(),
            base_version: self.base_version,
            edit_version: self.edit_version,
            input: self.input.as_str().to_owned(),
            attachments: self.attachments.clone(),
        }
    }

    pub(super) fn changed(&mut self) {
        self.edit_version = self
            .edit_version
            .checked_add(1)
            .expect("recovery edit version exhausted");
    }

    fn remove_selection(&mut self) -> bool {
        let Some(selection) = self.selection.take() else {
            return false;
        };
        if !Arc::ptr_eq(&selection.input, &self.input) {
            return false;
        }
        let (start, end) = selection.range();
        self.cursor = start;
        if start == end {
            return false;
        }
        Arc::make_mut(&mut self.input).drain(start..end);
        self.changed();
        true
    }

    fn insert(&mut self, text: &str, preserve_layout: bool) -> bool {
        let filtered = filtered_input_text(text, preserve_layout);
        let (start, end) =
            input_replacement_range(&self.input, self.cursor, self.selection.as_ref());
        if self.input.len() - (end - start) + filtered.len() > MAX_CONTEXT_FRAGMENT_BYTES {
            return false;
        }
        self.selection = None;
        if &self.input[start..end] != filtered.as_str() {
            Arc::make_mut(&mut self.input).replace_range(start..end, &filtered);
            self.changed();
        }
        self.cursor = start + filtered.len();
        self.scroll = usize::MAX;
        true
    }
}

impl TuiAdapter {
    pub(super) fn restore_recovery_edit(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        if self.recovery_edit_loaded {
            return Ok(());
        }
        let edit = runtime.recovery_edit().map_err(|error| {
            io::Error::other(format!("Could not restore recovery edit: {error}"))
        })?;
        self.recovery_edit_loaded = true;
        if let Some(edit) = edit {
            self.recovery_autosave.reset(edit.edit_version);
            self.deferred_recovery_edit = Some(edit);
            self.activate_deferred_recovery_edit();
        }
        Ok(())
    }

    pub(super) fn activate_deferred_recovery_edit(&mut self) {
        if self.recovery_panel.is_some()
            || self.pending_interaction().is_some()
            || self.pending_approval().is_some()
            || self.coding_child_prompt.is_some()
            || self.approval_note_draft.is_some()
            || self.pending_recovery_submission.is_some()
            || self.sessions.is_some()
            || self.source.is_some()
            || self.service_status.is_some()
            || self.help.is_some()
            || self.rewind_preview.is_some()
            || self.inspector.is_some()
            || self.search.is_some()
            || self.history_query.is_some()
            || self.model_picker.is_some()
            || self.option_picker.is_some()
            || self.permission_picker.is_some()
            || self.changes.is_open()
            || self.skills.is_open()
        {
            return;
        }
        if let Some(edit) = self.deferred_recovery_edit.take() {
            self.recovery_panel = Some(RecoveryPanel::Edit(RecoveryEditor::from_snapshot(edit)));
            self.show_notice("Restored the saved recovery edit.".to_owned());
        }
    }

    pub(super) fn clear_recovery_edit(&mut self, id: &str, base_version: u64) {
        if matches!(&self.recovery_panel, Some(RecoveryPanel::Edit(editor)) if editor.id == id && editor.base_version == base_version)
        {
            self.recovery_panel = None;
            self.recovery_autosave.reset(0);
        }
        if self
            .deferred_recovery_edit
            .as_ref()
            .is_some_and(|edit| edit.recovery_id == id && edit.base_version == base_version)
        {
            self.deferred_recovery_edit = None;
            self.recovery_autosave.reset(0);
        }
        self.update_activity_tick();
    }

    pub(super) fn sync_recovery_items(&mut self, runtime: &SessionRuntime) {
        self.recovery_items = Arc::new(runtime.recovered_inputs().to_vec());
        if let Some(RecoveryPanel::List { selected, .. }) = &mut self.recovery_panel
            && selected.as_ref().is_none_or(|id| {
                !self
                    .recovery_items
                    .iter()
                    .any(|item| &item.recovery_id == id)
            })
        {
            *selected = self
                .recovery_items
                .first()
                .map(|item| item.recovery_id.clone());
        }
    }

    pub(super) fn open_recovery_list(&mut self, runtime: &SessionRuntime) -> io::Result<()> {
        self.sync_recovery_items(runtime);
        self.recovery_panel = Some(RecoveryPanel::List {
            selected: self
                .recovery_items
                .first()
                .map(|item| item.recovery_id.clone()),
            scroll: 0,
        });
        self.draw()
    }

    fn selected_recovery(&self, runtime: &SessionRuntime) -> Option<RecoveredInput> {
        let RecoveryPanel::List {
            selected: Some(id), ..
        } = self.recovery_panel.as_ref()?
        else {
            return None;
        };
        runtime.resolve_recovered_input(id).ok().cloned()
    }

    fn open_recovery_editor(&mut self, runtime: &SessionRuntime, id: &str) {
        let item = match runtime.resolve_recovered_input(id) {
            Ok(item) => item.clone(),
            Err(error) => {
                self.show_notice(format!("Could not open recovered input: {error}"));
                return;
            }
        };
        if let Err(error) = runtime.check_recovery_edit_available(&item.recovery_id, item.version) {
            self.show_notice(format!("Could not open recovered input: {error}"));
            return;
        }
        if let Some(edit) = self.deferred_recovery_edit.as_ref() {
            if edit.recovery_id != item.recovery_id || edit.base_version != item.version {
                self.show_notice("Save or cancel the restored recovery edit first.".to_owned());
                return;
            }
            let edit = self
                .deferred_recovery_edit
                .take()
                .expect("restored edit exists");
            self.recovery_panel = Some(RecoveryPanel::Edit(RecoveryEditor::from_snapshot(edit)));
        } else {
            self.recovery_autosave.reset(0);
            self.recovery_panel = Some(RecoveryPanel::Edit(RecoveryEditor::from_item(&item)));
        }
    }

    fn recovery_detail(&mut self, item: &RecoveredInput) {
        let mut lines = vec![
            format!("ID: {}", item.recovery_id),
            format!("Status: {}", state_label(item.state)),
        ];
        if let Some(reason) = &item.reason {
            lines.push(format!("Reason: {reason}"));
        }
        lines.push(format!("Attachments: {}", item.attachments.len()));
        lines.extend(
            item.attachments
                .iter()
                .map(InputAttachmentSelection::display_label),
        );
        lines.push(String::new());
        lines.extend(item.input.lines().map(str::to_owned));
        self.service_status_title = Some("Recovered input".to_owned());
        self.service_status = Some(Arc::new(lines));
        self.service_status_scroll = 0;
        self.recovery_detail_copy = Some(Arc::new(item.input.clone()));
    }

    fn save_recovery_editor(&mut self, runtime: &mut SessionRuntime) {
        let Some(RecoveryPanel::Edit(editor)) = self.recovery_panel.as_ref() else {
            return;
        };
        let edit = editor.snapshot();
        match runtime.edit_recovered_input(&edit) {
            Ok(item) => {
                self.recovery_panel = None;
                self.recovery_autosave.reset(edit.edit_version);
                self.update_activity_tick();
                self.sync_recovery_items(runtime);
                self.show_notice(format!("Saved recovered input {}.", item.recovery_id));
            }
            Err(error) => self.fail_recovery_save(
                edit.edit_version,
                format!("Could not save recovered input {}: {error}. Press Enter to retry or Esc to cancel.", edit.recovery_id),
                &error,
            ),
        }
    }

    fn cancel_recovery_editor(&mut self, runtime: &mut SessionRuntime) {
        let Some(RecoveryPanel::Edit(editor)) = self.recovery_panel.as_ref() else {
            return;
        };
        let edit = editor.snapshot();
        match runtime.cancel_recovery_edit(&edit.recovery_id, edit.base_version) {
            Ok(()) => {
                self.recovery_panel = None;
                self.recovery_autosave.reset(edit.edit_version);
                self.update_activity_tick();
                self.sync_recovery_items(runtime);
            }
            Err(error) => self.fail_recovery_save(
                edit.edit_version,
                format!("Could not cancel recovered input {}: {error}. Press Esc to retry or Enter to save.", edit.recovery_id),
                &error,
            ),
        }
    }

    fn delete_recovery(&mut self, runtime: &mut SessionRuntime, item: &RecoveredInput) {
        match runtime.delete_recovered_input(&item.recovery_id, item.version) {
            Ok(()) => {
                self.clear_recovery_edit(&item.recovery_id, item.version);
                self.show_notice(format!("Deleted recovered input {}.", item.recovery_id));
            }
            Err(error) => self.show_notice(format!("Could not delete recovered input: {error}")),
        }
        self.sync_recovery_items(runtime);
    }

    fn check_recovery(&mut self, runtime: &mut SessionRuntime, item: &RecoveredInput) {
        let message = match runtime.check_recovered_input(&item.recovery_id, item.version) {
            Ok(InputCheckOutcome::Accepted) => {
                self.clear_recovery_edit(&item.recovery_id, item.version);
                "The original input was accepted.".to_owned()
            }
            Ok(InputCheckOutcome::Queued(_)) => {
                self.clear_recovery_edit(&item.recovery_id, item.version);
                "The original input is in /queue.".to_owned()
            }
            Ok(InputCheckOutcome::Rejected(item)) => {
                let reason = item
                    .reason
                    .as_deref()
                    .unwrap_or("The input was not accepted.");
                format!("{reason} The input can be edited or sent.")
            }
            Ok(InputCheckOutcome::Unknown(item)) => {
                let reason = item
                    .reason
                    .as_deref()
                    .unwrap_or("The original input is still unknown.");
                format!("{reason} Check again after reopening.")
            }
            Err(error) => format!("Could not check recovered input: {error}"),
        };
        self.sync_recovery_items(runtime);
        if let Err(error) = self.sync_durable_queue(runtime) {
            self.show_notice(format!("{message} Could not refresh queue: {error}"));
        } else {
            self.show_notice(message);
        }
    }

    fn send_recovery(
        &mut self,
        runtime: &mut SessionRuntime,
        item: &RecoveredInput,
    ) -> io::Result<OwnerAction<bool>> {
        let editing = matches!(
            &self.recovery_panel,
            Some(RecoveryPanel::Edit(editor)) if editor.id == item.recovery_id
        ) || self
            .deferred_recovery_edit
            .as_ref()
            .is_some_and(|edit| edit.recovery_id == item.recovery_id);
        if editing {
            self.show_notice(
                "Save or cancel the recovery edit before sending this input.".to_owned(),
            );
            self.draw()?;
            return Ok(OwnerAction::Ignore);
        }
        if self.block_unconfirmed_input(runtime) {
            self.draw()?;
            return Ok(OwnerAction::Ignore);
        }
        let source = Some(InputConsumption::Recovery {
            recovery_id: item.recovery_id.clone(),
            version: item.version,
        });
        if turn_in_progress(runtime) {
            match runtime.enqueue_interactive_follow_up(
                item.input.clone(),
                item.attachments.clone(),
                false,
                source,
            ) {
                Ok(EnqueueInputOutcome::Queued(entry, receipt)) => {
                    self.apply_input_receipt(&receipt);
                    self.install_queued_input(entry, &receipt);
                    self.show_notice("Recovered input queued as a new message.".to_owned());
                }
                Ok(EnqueueInputOutcome::Recovered(recovered, receipt)) => {
                    self.apply_input_receipt(&receipt);
                    self.queue_paused = true;
                    self.show_recovered_submission(&recovered);
                }
                Ok(EnqueueInputOutcome::NotReserved(candidate)) => {
                    let reason = candidate
                        .reason
                        .as_deref()
                        .unwrap_or("Recovery capacity is full");
                    self.show_notice(format!("Could not queue recovered input: {reason}"));
                }
                Err(error) => {
                    self.reservation_error(runtime, "Could not queue recovered input", &error)
                }
            }
            self.sync_recovery_items(runtime);
            self.draw()?;
            return Ok(OwnerAction::Ignore);
        }
        let command = RuntimeCommand::StartTurn {
            command_id: runtime.new_interactive_command_id(),
            expected_revision: runtime.projection().revision(),
            turn_id: start_turn_id(runtime),
            input: item.input.clone(),
            attachments: item.attachments.clone(),
        };
        let receipt = match runtime.reserve_interactive_input(&command, source) {
            Ok(InputAdmissionOutcome::Reserved(receipt)) => receipt,
            Ok(InputAdmissionOutcome::NotReserved(candidate)) => {
                let reason = candidate
                    .reason
                    .as_deref()
                    .unwrap_or("Recovery capacity is full");
                self.show_notice(format!("Could not send recovered input: {reason}"));
                self.draw()?;
                return Ok(OwnerAction::Ignore);
            }
            Err(error) => {
                self.reservation_error(runtime, "Could not send recovered input", &error);
                self.draw()?;
                return Ok(OwnerAction::Ignore);
            }
        };
        self.apply_input_receipt(&receipt);
        self.recovery_panel = None;
        Ok(self.reserved_command_action(runtime, command, receipt))
    }

    pub(super) fn draft_action(
        &mut self,
        runtime: &mut SessionRuntime,
        command: DraftCommand,
    ) -> io::Result<OwnerAction<bool>> {
        match command.clone() {
            DraftCommand::List => {
                self.clear_input();
                self.open_recovery_list(runtime)?;
            }
            DraftCommand::Show(id) => {
                match runtime.resolve_recovered_input(&id) {
                    Ok(item) => self.recovery_detail(item),
                    Err(error) => {
                        self.show_notice(format!("Could not select recovered input: {error}"))
                    }
                }
                self.draw()?;
            }
            DraftCommand::Edit(id) => {
                self.clear_input();
                self.open_recovery_editor(runtime, &id);
                self.draw()?;
            }
            DraftCommand::Save => {
                // The command itself is temporary; restore the retained
                // ordinary composer before performing this retry.
                if self.ordinary_hold.is_some() {
                    self.clear_input();
                }
                let now = self.autosave_now();
                self.composer_autosave.retry(now);
            }
            DraftCommand::Cancel => {
                if runtime.unconfirmed_input_reservation().is_some() {
                    self.clear_input();
                    self.cancel_unconfirmed_input(runtime)?;
                } else {
                    self.show_notice("No recovered input is being edited.".to_owned());
                    self.draw()?;
                }
            }
            DraftCommand::Clear => {
                let version = self
                    .composer_version
                    .checked_add(1)
                    .expect("composer version exhausted");
                let snapshot = crate::input::InteractiveInputSnapshot {
                    composer: codepursuit_storage::SessionInputDraft {
                        version,
                        input: String::new(),
                        attachments: Vec::new(),
                    },
                    recovery_edit: None,
                    unsubmitted: None,
                };
                match runtime.save_interactive_input_snapshot(&snapshot) {
                    Ok(()) => {
                        self.clear_ordinary_composer();
                        self.composer_version = version;
                        self.ordinary_version = version;
                        self.ordinary_hold = None;
                        self.history_draft = None;
                        self.history_draft_attachments.clear();
                        self.composer_autosave.reset(version);
                        self.update_activity_tick();
                        self.input_draft_loaded = true;
                        self.show_notice(
                            "Cleared retained input and attachments; nothing was sent.".to_owned(),
                        );
                    }
                    Err(error) => self.problem(runtime, &input_draft_save_problem(&error))?,
                }
                self.draw()?;
            }
            DraftCommand::Delete(id) | DraftCommand::Check(id) | DraftCommand::Send(id) => {
                let item = match runtime.resolve_recovered_input(&id) {
                    Ok(item) => item.clone(),
                    Err(error) => {
                        self.show_notice(format!("Could not select recovered input: {error}"));
                        self.draw()?;
                        return Ok(OwnerAction::Ignore);
                    }
                };
                self.clear_input();
                match command {
                    DraftCommand::Delete(_) => self.delete_recovery(runtime, &item),
                    DraftCommand::Check(_) => self.check_recovery(runtime, &item),
                    DraftCommand::Send(_) => return self.send_recovery(runtime, &item),
                    _ => unreachable!(),
                }
                self.draw()?;
            }
        }
        Ok(OwnerAction::Ignore)
    }

    pub(super) fn recovery_key(
        &mut self,
        key: KeyEvent,
        runtime: &mut SessionRuntime,
    ) -> io::Result<OwnerAction<bool>> {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('q' | 'Q'))
        {
            return self.exit_or_interrupt(runtime, RunExit::Success);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('n' | 'N'))
        {
            return Ok(OwnerAction::SwitchSession {
                destination: SessionDestination::New,
            });
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('p' | 'P'))
        {
            return self.open_sessions(runtime);
        }
        if key.code == KeyCode::F(3) {
            if let Some(notice) = self.display_notice() {
                self.service_status_title = Some("Notice".to_owned());
                self.service_status = Some(Arc::new(notice.lines().map(str::to_owned).collect()));
                self.service_status_scroll = 0;
            }
            self.draw()?;
            return Ok(OwnerAction::Ignore);
        }
        if matches!(self.recovery_panel, Some(RecoveryPanel::List { .. })) {
            let selected = self.selected_recovery(runtime);
            match key.code {
                KeyCode::Esc => self.recovery_panel = None,
                KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                    let delta = match key.code {
                        KeyCode::Up => -1,
                        KeyCode::Down => 1,
                        KeyCode::PageUp => -6,
                        _ => 6,
                    };
                    if let Some(RecoveryPanel::List { selected, scroll }) = &mut self.recovery_panel
                    {
                        let index = selected
                            .as_ref()
                            .and_then(|id| {
                                self.recovery_items
                                    .iter()
                                    .position(|item| &item.recovery_id == id)
                            })
                            .unwrap_or(0);
                        let next = index
                            .saturating_add_signed(delta)
                            .min(self.recovery_items.len().saturating_sub(1));
                        *selected = self
                            .recovery_items
                            .get(next)
                            .map(|item| item.recovery_id.clone());
                        *scroll = next.saturating_sub(3);
                    }
                }
                KeyCode::Enter => {
                    if let Some(item) = selected {
                        if item.state == RecoveredInputState::Rejected {
                            self.open_recovery_editor(runtime, &item.recovery_id);
                        } else {
                            self.recovery_detail(&item);
                        }
                    }
                }
                KeyCode::Char('i') => {
                    if let Some(item) = selected {
                        self.recovery_detail(&item);
                    }
                }
                KeyCode::Delete => {
                    if let Some(item) =
                        selected.filter(|item| item.state == RecoveredInputState::Rejected)
                    {
                        self.delete_recovery(runtime, &item);
                    }
                }
                KeyCode::Char('c') => {
                    if let Some(item) =
                        selected.filter(|item| item.state == RecoveredInputState::Unknown)
                    {
                        self.check_recovery(runtime, &item);
                    }
                }
                KeyCode::Char('s') => {
                    if let Some(item) =
                        selected.filter(|item| item.state == RecoveredInputState::Rejected)
                    {
                        return self.send_recovery(runtime, &item);
                    }
                }
                KeyCode::Char('y') => {
                    if let Some(item) = selected
                        && let Some(payload) = selection::bounded_copy(&item.input)
                    {
                        self.send_copy(payload)?;
                        return Ok(OwnerAction::Ignore);
                    }
                }
                _ => {}
            }
            self.draw()?;
            return Ok(OwnerAction::Ignore);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('g' | 'G'))
        {
            if self.pending_material.is_some() || runtime.pending_input_material().is_some() {
                self.show_notice(
                    "Save or discard the unsaved material before editing externally.".to_owned(),
                );
                self.draw()?;
                return Ok(OwnerAction::Ignore);
            }
            let input = match &self.recovery_panel {
                Some(RecoveryPanel::Edit(editor)) => editor.input.as_str().to_owned(),
                _ => return Ok(OwnerAction::Ignore),
            };
            self.external_edit(
                runtime,
                &input,
                MAX_INPUT_MATERIAL_BYTES,
                |ui, runtime, input| {
                    ui.apply_recovery_external_edit(input);
                    ui.persist_material_candidate(runtime);
                },
            )?;
            self.draw()?;
            return Ok(OwnerAction::Ignore);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('s' | 'S'))
        {
            let now = self.autosave_now();
            self.recovery_autosave.retry(now);
            self.draw()?;
            return Ok(OwnerAction::Ignore);
        }
        let Some(RecoveryPanel::Edit(editor)) = self.recovery_panel.as_mut() else {
            return Ok(OwnerAction::Ignore);
        };
        if let Some((line, cursor)) = editor.attachment_line.as_mut() {
            match key.code {
                KeyCode::Esc | KeyCode::Tab => editor.attachment_line = None,
                KeyCode::Enter => {
                    let command = line.clone();
                    let action = self.recovery_attachment_action(runtime, &command)?;
                    self.draw()?;
                    return Ok(action);
                }
                KeyCode::Backspace => {
                    let prev = previous_boundary(line, *cursor);
                    line.drain(prev..*cursor);
                    *cursor = prev;
                }
                KeyCode::Left => *cursor = previous_boundary(line, *cursor),
                KeyCode::Right => *cursor = next_boundary(line, *cursor),
                KeyCode::Char(c)
                    if !key.modifiers.intersects(
                        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                    ) =>
                {
                    line.insert(*cursor, c);
                    *cursor += c.len_utf8();
                }
                _ => {}
            }
            self.draw()?;
            return Ok(OwnerAction::Ignore);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('j' | 'J') => {
                    if !editor.insert("\n", true) {
                        self.show_notice("Recovered input reached the input limit.".to_owned());
                    }
                }
                KeyCode::Char('c' | 'C') => {
                    let payload = editor
                        .selection
                        .as_ref()
                        .filter(|s| Arc::ptr_eq(&s.input, &editor.input))
                        .and_then(|s| {
                            let (start, end) = s.range();
                            selection::bounded_copy(&editor.input[start..end])
                        })
                        .or_else(|| selection::bounded_copy(&editor.input));
                    if let Some(payload) = payload {
                        return self.send_copy(payload).map(|()| OwnerAction::Ignore);
                    }
                }
                KeyCode::Char('a' | 'A') => {
                    editor.cursor = current_line_start(&editor.input, editor.cursor)
                }
                KeyCode::Char('e' | 'E') => {
                    editor.cursor = current_line_end(&editor.input, editor.cursor)
                }
                _ => {}
            }
        } else {
            match key.code {
                KeyCode::Enter => {
                    self.save_recovery_editor(runtime);
                }
                KeyCode::Esc => self.cancel_recovery_editor(runtime),
                KeyCode::Tab => editor.attachment_line = Some((String::new(), 0)),
                KeyCode::Backspace => {
                    if !editor.remove_selection() {
                        let prev = previous_boundary(&editor.input, editor.cursor);
                        if prev != editor.cursor {
                            Arc::make_mut(&mut editor.input).drain(prev..editor.cursor);
                            editor.changed();
                        }
                        editor.cursor = prev;
                    }
                }
                KeyCode::Delete => {
                    if !editor.remove_selection() {
                        let next = next_boundary(&editor.input, editor.cursor);
                        if next != editor.cursor {
                            Arc::make_mut(&mut editor.input).drain(editor.cursor..next);
                            editor.changed();
                        }
                    }
                }
                KeyCode::Left => {
                    editor.selection = None;
                    editor.cursor = previous_boundary(&editor.input, editor.cursor);
                }
                KeyCode::Right => {
                    editor.selection = None;
                    editor.cursor = next_boundary(&editor.input, editor.cursor);
                }
                KeyCode::Home => {
                    editor.selection = None;
                    editor.cursor = current_line_start(&editor.input, editor.cursor);
                }
                KeyCode::End => {
                    editor.selection = None;
                    editor.cursor = current_line_end(&editor.input, editor.cursor);
                }
                KeyCode::Up | KeyCode::Down => {
                    editor.selection = None;
                    let rows = composer::InputRows::new(
                        &editor.input,
                        render::conversation_width(self.terminal_area.width).saturating_sub(4),
                    );
                    editor.cursor = rows
                        .move_vertical(editor.cursor, if key.code == KeyCode::Up { -1 } else { 1 });
                }
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::SUPER)
                        && !editor.insert(&c.to_string(), false) =>
                {
                    self.show_notice("Recovered input reached the input limit.".to_owned());
                }
                _ => {}
            }
        }
        if let Some(RecoveryPanel::Edit(editor)) = &mut self.recovery_panel {
            editor.scroll = usize::MAX;
        }
        self.draw()?;
        Ok(OwnerAction::Ignore)
    }

    pub(super) fn recovery_paste(&mut self, text: &str) {
        if let Some(RecoveryPanel::Edit(editor)) = &mut self.recovery_panel {
            if let Some((line, cursor)) = &mut editor.attachment_line {
                let filtered: String = text.chars().filter(|c| !c.is_control()).collect();
                line.insert_str(*cursor, &filtered);
                *cursor += filtered.len();
            } else if !editor.insert(text, true) {
                self.stage_material_candidate(text);
            }
        }
    }

    pub(super) fn apply_recovery_external_edit(&mut self, input: String) {
        if input.len() > MAX_CONTEXT_FRAGMENT_BYTES {
            self.stage_material_candidate(&input);
        } else if let Some(RecoveryPanel::Edit(editor)) = &mut self.recovery_panel {
            if editor.input.as_str() != input.as_str() {
                editor.changed();
            }
            editor.input = Arc::new(input);
            editor.cursor = editor.input.len();
            editor.selection = None;
            editor.scroll = usize::MAX;
        }
    }

    pub(super) fn recovery_mouse(&mut self, mouse: MouseEvent) {
        let Some(RecoveryPanel::Edit(editor)) = &mut self.recovery_panel else {
            return;
        };
        if editor.attachment_line.is_some() {
            return;
        }
        let interactions = self
            .mailbox
            .interactions
            .lock()
            .expect("TUI interactions lock poisoned");
        let hit = interactions.composer.as_ref();
        let position = hit.and_then(|hit| hit.position(&editor.input, mouse.column, mouse.row));
        if editor.scroll == usize::MAX {
            editor.scroll = hit.map_or(0, render::ComposerHit::scroll_position);
        }
        drop(interactions);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(position) = position {
                    editor.cursor = position;
                    editor.selection = Some(ComposerSelection::new(
                        Arc::clone(&editor.input),
                        position,
                        position,
                    ));
                }
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) => {
                if let (Some(position), Some(selection)) = (position, editor.selection.as_mut())
                    && Arc::ptr_eq(&selection.input, &editor.input)
                {
                    selection.spans.active = position;
                    editor.cursor = position;
                }
            }
            MouseEventKind::ScrollUp => editor.scroll = editor.scroll.saturating_sub(3),
            MouseEventKind::ScrollDown => editor.scroll = editor.scroll.saturating_add(3),
            _ => {}
        }
    }

    fn recovery_attachment_action(
        &mut self,
        runtime: &mut SessionRuntime,
        command: &str,
    ) -> io::Result<OwnerAction<bool>> {
        if matches!(
            command.trim(),
            "/exit --without-saving" | "/quit --without-saving"
        ) {
            return self.exit_without_saving(runtime);
        }
        if let Some(command) = crate::input::material_command(command.trim()) {
            match command {
                Ok(command) => {
                    if let Some(RecoveryPanel::Edit(editor)) = &mut self.recovery_panel {
                        editor.attachment_line = None;
                    }
                    self.material_action(runtime, command)?;
                }
                Err(error) => self.show_notice(error),
            }
            return Ok(OwnerAction::Ignore);
        }
        if let Some(command) = crate::input::image::command(command.trim()) {
            return self.image_action(runtime, command);
        }
        let Some(command) = attachment_command(command.trim()) else {
            self.show_notice(
                "Use /material, /image, /attach, /attach PATH, /attach-lines RANGE PATH, or /detach PATH."
                    .to_owned(),
            );
            return Ok(OwnerAction::Ignore);
        };
        let Some(RecoveryPanel::Edit(editor)) = &mut self.recovery_panel else {
            return Ok(OwnerAction::Ignore);
        };
        let result: Result<(String, Option<source::SourcePanel>), String> = (|| match command {
            AttachmentCommand::List => Ok((
                String::new(),
                Some(source::SourcePanel::message(
                    "Attachments in recovered input".to_owned(),
                    crate::input::attachment_summary(runtime, &editor.attachments),
                )),
            )),
            AttachmentCommand::Attach(raw) => {
                let path = interactive_attachment_path(&raw)?;
                let selection = InputAttachmentSelection::whole_file(path.clone());
                if !editor.attachments.contains(&selection) {
                    editor.attachments.push(selection);
                    editor.changed();
                }
                Ok((format!("Attached: {}", path.as_str()), None))
            }
            AttachmentCommand::Detach(raw) => {
                let path = interactive_attachment_path(&raw)?;
                let previous_len = editor.attachments.len();
                editor.attachments.retain(|item| item.path() != &path);
                if editor.attachments.len() != previous_len {
                    editor.changed();
                }
                Ok((format!("Detached: {}", path.as_str()), None))
            }
            AttachmentCommand::AttachLines { range, path } => {
                let range = parse_attachment_line_range(&range)?;
                let path = interactive_attachment_path(&path)?;
                let preview =
                    preview_attachment_lines(runtime.workspace_handle().as_ref(), &path, range)
                        .map_err(|error| error.to_string())?;
                let selection =
                    InputAttachmentSelection::lines(path.clone(), range, preview.digest);
                if let Some(index) = editor
                    .attachments
                    .iter()
                    .position(|item| item.path() == &path && item.line_range() == Some(range))
                {
                    if editor.attachments[index] != selection {
                        editor.attachments[index] = selection;
                        editor.changed();
                    }
                } else {
                    editor.attachments.push(selection);
                    editor.changed();
                }
                Ok((
                    String::new(),
                    Some(source::SourcePanel::attachment(path, range, preview.bytes)),
                ))
            }
        })();
        match result {
            Ok((message, panel)) => {
                editor.attachment_line = None;
                self.source = panel;
                if !message.is_empty() {
                    self.show_notice(message);
                } else if self.source.is_some() {
                    self.clear_notice();
                }
            }
            Err(error) => self.show_notice(format!("Attachment: {error}")),
        }
        Ok(OwnerAction::Ignore)
    }
}

pub(super) fn state_label(state: RecoveredInputState) -> &'static str {
    match state {
        RecoveredInputState::Rejected => "Rejected",
        RecoveredInputState::Pending => "Pending",
        RecoveredInputState::Unknown => "Unknown",
    }
}
