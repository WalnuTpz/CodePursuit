//! A keyboard and system dictation both deliver terminal text. Keep editing
//! and preview local until the user returns to the ordinary composer.
use super::{
    ComposerSelection, DecisionFrame, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    OrdinaryDraft, OwnerAction, RunExit, SessionRuntime, TuiAdapter, TuiInput, current_line_end,
    current_line_start, editing, is_command_or_shell, turn_in_progress, ui_text,
};
use std::{io, sync::Arc, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Writing(Instant),
    Preview(Instant),
}

impl Phase {
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Writing(_) => ui_text(" Text only · No recording ", " 仅接收文字 · 不录音 "),
            Self::Preview(_) => ui_text(" Preview · Not sent ", " 预览 · 未发送 "),
        }
    }

    pub(super) fn hint(self) -> &'static str {
        match self {
            Self::Writing(_) => ui_text(
                " F9/Esc preview · Enter newline",
                " F9/Esc 停止并预览 · Enter 换行",
            ),
            Self::Preview(_) => ui_text(
                " F9 edit · F10 keep draft · Ctrl+X restore original",
                " F9 修改 · F10 保留草稿 · Ctrl+X 恢复原稿",
            ),
        }
    }
}

pub(super) struct Dictation {
    pub(super) phase: Phase,
    original: Arc<String>,
    cursor: usize,
    selection: Option<ComposerSelection>,
    undo: editing::Undo<editing::ComposerEdit>,
}

fn stops_writing(key: KeyEvent) -> bool {
    key == KeyCode::F(9).into()
        || key == KeyCode::Esc.into()
        || key == KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
}

impl TuiAdapter {
    fn start_dictation(&mut self, runtime: &SessionRuntime) {
        if self.decision_frame() != DecisionFrame::Ordinary || self.composer_covered() {
            return;
        }
        if !self.composer_enabled(runtime)
            || turn_in_progress(runtime)
            || runtime.has_live_background_supervisors()
            || self.pending_approval().is_some()
            || self.coding_child_prompt.is_some()
            || self.model_discovery_loading
            || self.review_preflight_active
            || self.unconfirmed_composer.is_some()
            || !self.input_draft_loaded
            || self.ordinary_hold.is_some()
            || self.history_draft.is_some()
            || is_command_or_shell(&self.input)
        {
            self.show_notice(
                ui_text(
                    "Use F9 in an idle message draft, outside commands and history.",
                    "请在空闲的普通草稿中按 F9，先退出命令或历史记录。",
                )
                .to_owned(),
            );
            return;
        }
        self.dictation = Some(Dictation {
            phase: Phase::Writing(Instant::now()),
            original: Arc::clone(&self.input),
            cursor: self.input_cursor,
            selection: self.composer_selection.clone(),
            undo: std::mem::take(&mut self.undo),
        });
        self.selection = None;
        self.expandable_focus = None;
        self.notice = None;
        self.dismiss_completion();
        self.follow_composer_cursor();
    }

    // Keep the original undo history separate. After acceptance a single
    // undo restores the entire pre-dictation selection, including its cursor.
    fn finish_dictation(&mut self, keep: bool) {
        let Some(saved) = self.dictation.take() else {
            return;
        };
        self.ordinary_hold = None;
        self.undo = saved.undo;
        let edited = std::mem::replace(&mut self.input, saved.original);
        let cursor = std::mem::replace(&mut self.input_cursor, saved.cursor);
        self.composer_selection = saved.selection;
        let changed = self.input != edited;
        if keep {
            if changed {
                self.record_edit(None, false);
            }
            self.input = edited;
            self.input_cursor = cursor;
            self.composer_selection = None;
        } else if changed {
            self.advance_composer_version();
            self.observe_ordinary_change();
        }
        self.dismiss_completion();
        self.follow_composer_cursor();
        self.notice = None;
    }

    pub(super) fn unsaved_dictation(&self) -> bool {
        self.dictation.is_some() && is_command_or_shell(&self.input)
    }

    pub(super) fn interrupt_dictation(&mut self) {
        if self.dictation.is_none() {
            return;
        }
        if let Some(held) = self.ordinary_hold.take() {
            self.input = held.input;
            self.input_cursor = held.cursor;
        }
        self.finish_dictation(true);
    }

    pub(super) fn dictation_action(
        &mut self,
        input: &TuiInput,
        runtime: &SessionRuntime,
    ) -> io::Result<Option<OwnerAction<bool>>> {
        let event = match input {
            TuiInput::Observed(event, displayed) => {
                if matches!(
                    displayed,
                    DecisionFrame::Dictation(_) | DecisionFrame::HiddenDictation(_)
                ) || self.dictation.is_some()
                {
                    let current = self.decision_frame();
                    // While hidden, only stop writing or save and exit.
                    // Never resume, accept or discard an unseen draft.
                    let hidden_control = matches!(current, DecisionFrame::Dictation(_))
                        && *displayed == current.displayed(false)
                        && matches!(event, Event::Key(key)
                                if *key == KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)
                                    || (matches!(current, DecisionFrame::Dictation(Phase::Writing(_)))
                                        && stops_writing(*key)));
                    if *displayed != current && !hidden_control {
                        return Ok(Some(OwnerAction::Ignore));
                    }
                }
                event
            }
            TuiInput::Terminal(event) => event,
            _ => return Ok(None),
        };
        let toggle = matches!(event, Event::Key(key) if *key == KeyCode::F(9).into());
        let Some(saved) = &self.dictation else {
            if !toggle {
                return Ok(None);
            }
            if !matches!(input, TuiInput::Observed(_, frame) if *frame != DecisionFrame::Ordinary) {
                self.start_dictation(runtime);
                self.draw()?;
            }
            return Ok(Some(OwnerAction::Ignore));
        };
        let preview = matches!(saved.phase, Phase::Preview(_));
        // A draft has no persisted input mode. Keep the last safe version
        // for autosave and reopen, even when undo or deletion reveals / or !.
        let safe = (!preview && self.ordinary_hold.is_none()).then(|| OrdinaryDraft {
            input: Arc::clone(&self.input),
            cursor: self.input_cursor,
        });
        match event {
            Event::Mouse(_) => return Ok(Some(OwnerAction::Ignore)),
            Event::Paste(text) if !preview => self.insert_layout(text),
            Event::Paste(_) => return Ok(Some(OwnerAction::Ignore)),
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                let ctrl = key.modifiers == KeyModifiers::CONTROL;
                if ctrl && key.code == KeyCode::Char('s') {
                    self.composer_autosave.retry(self.autosave_now());
                } else if (preview && *key == KeyCode::F(10).into())
                    || (ctrl && key.code == KeyCode::Char('q'))
                {
                    if self.unsaved_dictation() {
                        return Ok(Some(OwnerAction::Ignore));
                    }
                    if ctrl {
                        return self.exit_or_interrupt(runtime, RunExit::Success).map(Some);
                    }
                    self.finish_dictation(true);
                } else if preview && ctrl && key.code == KeyCode::Char('x') {
                    self.finish_dictation(false);
                } else if (preview && toggle) || (!preview && stops_writing(*key)) {
                    let mode = self.dictation.as_mut().expect("active dictation");
                    mode.phase = if preview {
                        Phase::Writing(Instant::now())
                    } else {
                        Phase::Preview(Instant::now())
                    };
                    self.notice = None;
                } else {
                    self.dictation_edit(*key, preview);
                }
            }
            Event::Key(key) => {
                if !preview
                    && key.kind == KeyEventKind::Repeat
                    && let KeyCode::Char(c) = key.code
                    && (key.modifiers - KeyModifiers::SHIFT).is_empty()
                    && !c.is_control()
                {
                    self.insert(&c.to_string());
                }
            }
            _ => return Ok(None),
        }
        if !preview {
            if self.unsaved_dictation() {
                if let Some(saved) = safe {
                    self.ordinary_hold = Some(saved);
                }
            } else {
                self.ordinary_hold = None;
            }
        }
        self.draw()?;
        Ok(Some(OwnerAction::Ignore))
    }

    // Use the composer's editing primitives without history recall, slash
    // commands, implicit image attachments, editor launch or queue actions.
    fn dictation_edit(&mut self, key: KeyEvent, preview: bool) {
        if (!preview || matches!(key.code, KeyCode::Left | KeyCode::Right))
            && self.edit_shortcut(key)
        {
            return;
        }
        match key.code {
            KeyCode::Up | KeyCode::Down => {
                let direction = if key.code == KeyCode::Up { -1 } else { 1 };
                self.input_cursor = self
                    .input_rows()
                    .move_vertical(self.input_cursor, direction);
            }
            KeyCode::Home => self.input_cursor = current_line_start(&self.input, self.input_cursor),
            KeyCode::End => self.input_cursor = current_line_end(&self.input, self.input_cursor),
            _ if preview => return,
            KeyCode::Enter => self.insert_layout("\n"),
            KeyCode::Char('j') if key.modifiers == KeyModifiers::CONTROL => {
                self.insert_layout("\n")
            }
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            KeyCode::Char(c)
                if !c.is_control() && (key.modifiers - KeyModifiers::SHIFT).is_empty() =>
            {
                self.insert(&c.to_string());
            }
            _ => return,
        }
        self.composer_selection = None;
        self.follow_composer_cursor();
    }
}
