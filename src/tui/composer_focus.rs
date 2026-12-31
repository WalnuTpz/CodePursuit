use super::{
    InputAttachmentSelection, OrdinaryDraft, TuiAdapter, is_temporary_composer_input, render,
};
use std::sync::Arc;
use std::time::Instant;

pub(super) struct AnswerFocus {
    turn_id: super::TurnId,
    tool_call_id: super::ToolCallId,
    intent_digest: String,
    pub(super) since: Instant,
    dismissed_completion: Option<usize>,
    draft_undo: super::editing::Undo<super::editing::ComposerEdit>,
}

pub(super) struct ClearedDraft {
    input: Arc<String>,
    cursor: usize,
    attachments: Vec<InputAttachmentSelection>,
}

impl TuiAdapter {
    // Cursor movement within a dismissed @ mention keeps the popup closed.
    // A content edit invalidates the offset in advance_composer_version.
    fn completion_start(&self) -> usize {
        render::file_token(&self.input, self.input_cursor).map_or(0, |(start, _)| start)
    }

    pub(super) fn completion_allowed(&self) -> bool {
        self.coding_child_prompt.is_none()
            && self.history_query.is_none()
            && self.approval_focus.is_none()
            && !(self.pending_interaction().is_some() && self.input.trim_start().starts_with('/'))
            && self
                .dismissed_completion
                .is_none_or(|start| start != self.completion_start())
    }

    pub(super) fn dismiss_completion(&mut self) {
        self.dismissed_completion = Some(self.completion_start());
        self.command_selection = 0;
    }

    pub(super) fn clear_from_keyboard(&mut self) {
        if self.ordinary_hold.is_some()
            || self.pending_interaction().is_some()
            || (is_temporary_composer_input(&self.input) && !self.ordinary_slash_input)
        {
            self.clear_input();
            return;
        }
        let (input, cursor, attachments) = self.composer_draft_snapshot();
        self.clear_ordinary_composer();
        if !input.is_empty() || !attachments.is_empty() {
            self.cleared_draft = Some(ClearedDraft {
                input,
                cursor,
                attachments,
            });
        }
    }

    pub(super) fn can_restore_cleared(&self) -> bool {
        self.cleared_draft.is_some()
            && self.input.is_empty()
            && self.attachments.is_empty()
            && self.ordinary_hold.is_none()
            && self.history_draft.is_none()
            && self.pending_interaction().is_none()
            && self.pending_approval().is_none()
            && self.coding_child_prompt.is_none()
    }

    pub(super) fn restore_cleared(&mut self) {
        let draft = self
            .cleared_draft
            .take()
            .expect("F5 requires a cleared draft");
        self.input = draft.input;
        self.input_cursor = draft.cursor;
        self.attachments = draft.attachments;
        self.ordinary_slash_input = is_temporary_composer_input(&self.input);
        self.advance_composer_version();
        self.observe_ordinary_change();
        self.dismiss_completion();
        self.follow_composer_cursor();
    }

    pub(super) fn sync_answer_focus(&mut self) {
        let Some((turn_id, question)) = self
            .view
            .runtime
            .turn
            .as_ref()
            .and_then(|turn| Some((&turn.turn_id, turn.pending_interaction.as_ref()?)))
        else {
            if let Some(focus) = self.answer_focus.take() {
                self.clear_input();
                self.dismissed_completion = focus.dismissed_completion;
                self.undo = focus.draft_undo;
                if self.inspector.is_none() {
                    self.inspector_scroll = 0;
                }
            }
            return;
        };
        if self.answer_focus.as_ref().is_some_and(|focus| {
            &focus.turn_id == turn_id
                && focus.tool_call_id == question.tool_call_id
                && focus.intent_digest == question.intent_digest
        }) {
            return;
        }
        // Several questions can share a Turn. Suspend the follow-up just once.
        let (dismissed_completion, draft_undo) = match self.answer_focus.take() {
            Some(previous) => {
                self.pending_user_response = None;
                (previous.dismissed_completion, previous.draft_undo)
            }
            None if self.ordinary_hold.is_none() && self.history_draft.is_none() => (
                self.dismissed_completion.take(),
                std::mem::take(&mut self.undo),
            ),
            None => (None, Default::default()),
        };
        self.answer_focus = Some(AnswerFocus {
            turn_id: turn_id.clone(),
            tool_call_id: question.tool_call_id.clone(),
            intent_digest: question.intent_digest.clone(),
            since: Instant::now(),
            dismissed_completion,
            draft_undo,
        });
        if self.history_draft.is_some() {
            self.restore_history_draft();
        }
        if self.ordinary_hold.is_none() {
            self.ordinary_hold = Some(OrdinaryDraft {
                input: Arc::clone(&self.input),
                cursor: self.input_cursor,
            });
        }
        // The ordinary hold remains the autosave source while a question is open.
        self.clear_input();
        if self.inspector.is_none() {
            self.inspector_scroll = 0;
        }
    }
}
