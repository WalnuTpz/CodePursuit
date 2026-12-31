use super::{DecisionFrame, Event, KeyCode, KeyEvent, KeyModifiers, TuiInput};
use crate::interface::{RuntimeSnapshot, SnapshotTurnState};
#[cfg(test)]
use crate::interface::{TurnSnapshot, UserInteractionSnapshot};
use codepursuit_protocol::{ApprovalId, ToolCallId, TurnId};
#[cfg(test)]
use codepursuit_protocol::{ContextEpoch, Revision};
use std::time::{Duration, Instant};

const LONG_TURN_NOTIFICATION_AFTER: Duration = Duration::from_secs(5);

// A PTY can deliver the initial Esc separately from the rest of a focus
// report. Crossterm then emits ordinary keys. Preserve the displayed frame
// of each key if the sequence turns out to be keyboard input.
pub(super) struct FocusPrefix {
    pub(super) deadline: Instant,
    escape: TuiInput,
    bracket: Option<DecisionFrame>,
}

impl FocusPrefix {
    const GAP: Duration = Duration::from_millis(175);

    fn accepts(frame: DecisionFrame) -> bool {
        matches!(
            frame,
            DecisionFrame::Ordinary
                | DecisionFrame::Question(_)
                | DecisionFrame::Dictation(_)
                | DecisionFrame::HiddenDictation(_)
        )
    }

    pub(super) fn decode(
        pending: &mut Option<Self>,
        input: Option<TuiInput>,
        now: Instant,
    ) -> [Option<TuiInput>; 3] {
        if let Some(prefix) = pending
            && now < prefix.deadline
        {
            match (&input, prefix.bracket) {
                (None | Some(TuiInput::Terminal(Event::Resize(..))), _) => {
                    return [None, None, input];
                }
                (Some(TuiInput::Observed(Event::Key(key), frame)), None)
                    if Self::accepts(*frame) && *key == KeyCode::Char('[').into() =>
                {
                    prefix.bracket = Some(*frame);
                    prefix.deadline = now + Self::GAP;
                    return [None, None, None];
                }
                (Some(TuiInput::Observed(Event::Key(key), frame)), Some(_))
                    if Self::accepts(*frame)
                        && matches!(key.code, KeyCode::Char('I' | 'O'))
                        && *key == KeyEvent::new(key.code, KeyModifiers::SHIFT) =>
                {
                    let focus = if key.code == KeyCode::Char('I') {
                        Event::FocusGained
                    } else {
                        Event::FocusLost
                    };
                    *pending = None;
                    return [None, None, Some(TuiInput::Terminal(focus))];
                }
                _ => {}
            }
        }
        let mut ready = [None, None, input];
        if let Some(prefix) = pending.take() {
            ready[0] = Some(prefix.escape);
            ready[1] = prefix
                .bracket
                .map(|frame| TuiInput::Observed(Event::Key(KeyCode::Char('[').into()), frame));
        }
        // Esc must leave an approval or permission picker immediately.
        if let Some(escape) = ready[2].take_if(|event| match event {
            TuiInput::OrdinaryEscape(_) => true,
            TuiInput::Observed(Event::Key(key), frame) => {
                Self::accepts(*frame) && *key == KeyCode::Esc.into()
            }
            _ => false,
        }) {
            *pending = Some(Self {
                deadline: now + Self::GAP,
                escape,
                bracket: None,
            });
        }
        ready
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingAttention {
    Approval(ApprovalId),
    Question(TurnId, ToolCallId),
}

/// Per-TUI notification state. It observes only the current owner snapshot and
/// carries no durable state between TUI processes.
pub(super) struct TuiNotifications {
    enabled: bool,
    focused: Option<bool>,
    observed_turn: Option<(TurnId, Instant)>,
    interrupting_turn: Option<TurnId>,
    terminal_turn: Option<TurnId>,
    last_pending_attention: Option<PendingAttention>,
    last_child_prompt: Option<ApprovalId>,
}

impl TuiNotifications {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            focused: None,
            observed_turn: None,
            interrupting_turn: None,
            terminal_turn: None,
            last_pending_attention: None,
            last_child_prompt: None,
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn focus_changed(&mut self, focused: bool) {
        self.focused = Some(focused);
    }

    // Switching sessions keeps the terminal attached. Only focus carries over.
    pub(super) fn inherit_focus(&mut self, previous: &Self) {
        self.focused = previous.focused;
    }

    pub(super) fn reset_focus(&mut self) {
        self.focused = None;
    }

    /// Establish a baseline for startup, resume, or an in-process Session
    /// switch. Existing history is not an attention event.
    pub(super) fn seed(
        &mut self,
        snapshot: &RuntimeSnapshot,
        actionable_approval: Option<ApprovalId>,
        now: Instant,
    ) {
        self.observed_turn = snapshot
            .turn
            .as_ref()
            .and_then(|turn| is_in_progress(turn.state).then(|| (turn.turn_id.clone(), now)));
        self.interrupting_turn = snapshot.turn.as_ref().and_then(|turn| {
            (turn.state == SnapshotTurnState::Interrupting).then(|| turn.turn_id.clone())
        });
        self.terminal_turn = snapshot
            .turn
            .as_ref()
            .and_then(|turn| is_terminal(turn.state).then(|| turn.turn_id.clone()));
        self.last_pending_attention = current_pending_attention(snapshot, actionable_approval);
    }

    /// Return true once for a newly observed approval, question, long Turn
    /// completion, or failure/recovery transition.
    pub(super) fn state_changed(
        &mut self,
        previous_turn: Option<(TurnId, SnapshotTurnState)>,
        current: &RuntimeSnapshot,
        actionable_approval: Option<ApprovalId>,
        now: Instant,
    ) -> bool {
        let mut signal = false;
        let current_pending = current_pending_attention(current, actionable_approval);
        if current_pending != self.last_pending_attention {
            let has_new_pending = current_pending.is_some();
            self.last_pending_attention = current_pending;
            if has_new_pending {
                signal = true;
                // The identity is consumed even while focused, so losing focus
                // cannot replay an attention item already visible in the TUI.
            }
        }

        let current_turn = current.turn.as_ref();
        let observed_start = current_turn.and_then(|turn| {
            self.observed_turn
                .as_ref()
                .and_then(|(id, started)| (id == &turn.turn_id).then_some(*started))
        });

        if let Some(turn) = current_turn {
            if turn.state == SnapshotTurnState::Interrupting {
                self.interrupting_turn = Some(turn.turn_id.clone());
            }
            let same_turn = previous_turn
                .as_ref()
                .is_some_and(|(id, _)| id == &turn.turn_id);
            let newly_terminal = self.terminal_turn.as_ref() != Some(&turn.turn_id);
            let was_interrupted = self.interrupting_turn.as_ref() == Some(&turn.turn_id)
                || previous_turn.as_ref().is_some_and(|(id, state)| {
                    id == &turn.turn_id && *state == SnapshotTurnState::Interrupting
                });

            match turn.state {
                SnapshotTurnState::Active | SnapshotTurnState::Committing => {
                    if observed_start.is_none() {
                        self.observed_turn = Some((turn.turn_id.clone(), now));
                    }
                    if !same_turn {
                        self.terminal_turn = None;
                        self.interrupting_turn = None;
                    }
                }
                SnapshotTurnState::Interrupting => {
                    if observed_start.is_none() {
                        self.observed_turn = Some((turn.turn_id.clone(), now));
                    }
                }
                SnapshotTurnState::Committed => {
                    let long_completion = same_turn
                        && previous_turn
                            .as_ref()
                            .is_some_and(|(_, state)| is_in_progress(*state))
                        && observed_start.is_some_and(|started| {
                            now.saturating_duration_since(started) >= LONG_TURN_NOTIFICATION_AFTER
                        })
                        && !was_interrupted;
                    if newly_terminal && long_completion {
                        signal = true;
                    }
                    self.terminal_turn = Some(turn.turn_id.clone());
                    self.observed_turn = None;
                    self.interrupting_turn = None;
                }
                SnapshotTurnState::Failed | SnapshotTurnState::RecoveryRequired => {
                    let new_failure = newly_terminal
                        && (!same_turn
                            || previous_turn
                                .as_ref()
                                .is_some_and(|(_, state)| *state != turn.state))
                        && !was_interrupted;
                    if new_failure {
                        signal = true;
                    }
                    self.terminal_turn = Some(turn.turn_id.clone());
                    self.observed_turn = None;
                    self.interrupting_turn = None;
                }
                SnapshotTurnState::Interrupted => {
                    self.terminal_turn = Some(turn.turn_id.clone());
                    self.observed_turn = None;
                    self.interrupting_turn = None;
                }
            }
        } else {
            self.observed_turn = None;
            self.interrupting_turn = None;
            self.terminal_turn = None;
        }

        signal && self.should_emit()
    }

    pub(super) fn coding_child_prompt(&mut self, approval_id: ApprovalId) -> bool {
        if self.last_child_prompt.as_ref() == Some(&approval_id) {
            return false;
        }
        self.last_child_prompt = Some(approval_id);
        self.should_emit()
    }

    fn should_emit(&self) -> bool {
        self.enabled && self.focused != Some(true)
    }
}

fn current_pending_attention(
    snapshot: &RuntimeSnapshot,
    actionable_approval: Option<ApprovalId>,
) -> Option<PendingAttention> {
    let turn = snapshot.turn.as_ref()?;
    actionable_approval
        .map(PendingAttention::Approval)
        .or_else(|| {
            turn.pending_interaction.as_ref().map(|interaction| {
                PendingAttention::Question(turn.turn_id.clone(), interaction.tool_call_id.clone())
            })
        })
}

pub(super) fn is_in_progress(state: SnapshotTurnState) -> bool {
    matches!(
        state,
        SnapshotTurnState::Active | SnapshotTurnState::Interrupting | SnapshotTurnState::Committing
    )
}

fn is_terminal(state: SnapshotTurnState) -> bool {
    matches!(
        state,
        SnapshotTurnState::Committed
            | SnapshotTurnState::Interrupted
            | SnapshotTurnState::Failed
            | SnapshotTurnState::RecoveryRequired
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interface::ApprovalSnapshot;

    fn snapshot(
        id: &str,
        state: SnapshotTurnState,
        approval: Option<&str>,
        question: Option<&str>,
    ) -> RuntimeSnapshot {
        RuntimeSnapshot {
            revision: Revision(0),
            context_epoch: ContextEpoch(0),
            turn: Some(TurnSnapshot {
                turn_id: TurnId::new(id).unwrap(),
                state,
                pending_approvals: approval
                    .map(|id| {
                        vec![ApprovalSnapshot {
                            approval_id: ApprovalId::new(id).unwrap(),
                            tool_call_id: ToolCallId::new("call").unwrap(),
                            intent_digest: "digest".to_owned(),
                        }]
                    })
                    .unwrap_or_default(),
                pending_interaction: question.map(|question| UserInteractionSnapshot {
                    tool_call_id: ToolCallId::new(question).unwrap(),
                    intent_digest: "digest".to_owned(),
                    question: "question".to_owned(),
                    choices: None,
                }),
            }),
            current_turn_failure_reason: None,
            current_attempt_observation: None,
            current_provider_observation: None,
            current_provider_observation_omitted: false,
            current_provider_retry: None,
            background_tasks: Vec::new(),
            background_task_history: None,
        }
    }

    fn previous_turn(snapshot: &RuntimeSnapshot) -> Option<(TurnId, SnapshotTurnState)> {
        snapshot
            .turn
            .as_ref()
            .map(|turn| (turn.turn_id.clone(), turn.state))
    }

    #[test]
    fn notifications_are_opt_in_and_unknown_focus_allows_a_new_pending_action() {
        let start = Instant::now();
        let active = snapshot("turn", SnapshotTurnState::Active, None, None);
        let waiting = snapshot("turn", SnapshotTurnState::Active, Some("approval"), None);
        let mut disabled = TuiNotifications::new(false);
        disabled.seed(&active, None, start);
        assert!(!disabled.state_changed(
            previous_turn(&active),
            &waiting,
            Some(ApprovalId::new("approval").unwrap()),
            start + Duration::from_secs(1)
        ));

        let mut enabled = TuiNotifications::new(true);
        enabled.seed(&active, None, start);
        let approval = Some(ApprovalId::new("approval").unwrap());
        assert!(enabled.state_changed(
            previous_turn(&active),
            &waiting,
            approval.clone(),
            start + Duration::from_secs(1)
        ));
        assert!(!enabled.state_changed(
            previous_turn(&waiting),
            &waiting,
            approval,
            start + Duration::from_secs(2)
        ));
    }

    #[test]
    fn focus_suppresses_an_action_without_replaying_it_on_focus_loss() {
        let start = Instant::now();
        let active = snapshot("turn", SnapshotTurnState::Active, None, None);
        let first = snapshot("turn", SnapshotTurnState::Active, Some("first"), None);
        let second = snapshot("turn", SnapshotTurnState::Active, Some("second"), None);
        let mut notifications = TuiNotifications::new(true);
        notifications.seed(&active, None, start);
        notifications.focus_changed(true);
        assert!(!notifications.state_changed(
            previous_turn(&active),
            &first,
            Some(ApprovalId::new("first").unwrap()),
            start + Duration::from_secs(1)
        ));
        notifications.focus_changed(false);
        assert!(!notifications.state_changed(
            previous_turn(&first),
            &first,
            Some(ApprovalId::new("first").unwrap()),
            start + Duration::from_secs(2)
        ));
        assert!(notifications.state_changed(
            previous_turn(&first),
            &second,
            Some(ApprovalId::new("second").unwrap()),
            start + Duration::from_secs(3)
        ));
        assert!(!notifications.state_changed(
            previous_turn(&second),
            &second,
            Some(ApprovalId::new("second").unwrap()),
            start + Duration::from_secs(4)
        ));
    }

    #[test]
    fn only_long_completion_and_new_failures_notify_and_interruption_stays_quiet() {
        let start = Instant::now();
        let active = snapshot("turn", SnapshotTurnState::Active, None, None);
        let completed = snapshot("turn", SnapshotTurnState::Committed, None, None);
        let mut long = TuiNotifications::new(true);
        long.seed(&active, None, start);
        assert!(long.state_changed(
            previous_turn(&active),
            &completed,
            None,
            start + Duration::from_secs(5)
        ));

        let mut short = TuiNotifications::new(true);
        short.seed(&active, None, start);
        assert!(!short.state_changed(
            previous_turn(&active),
            &completed,
            None,
            start + Duration::from_secs(4)
        ));

        let failed = snapshot("turn", SnapshotTurnState::Failed, None, None);
        let mut failure = TuiNotifications::new(true);
        failure.seed(&active, None, start);
        assert!(failure.state_changed(
            previous_turn(&active),
            &failed,
            None,
            start + Duration::from_secs(1)
        ));
        assert!(!failure.state_changed(
            previous_turn(&failed),
            &failed,
            None,
            start + Duration::from_secs(2)
        ));

        let interrupting = snapshot("turn", SnapshotTurnState::Interrupting, None, None);
        let interrupted = snapshot("turn", SnapshotTurnState::Interrupted, None, None);
        let mut canceled = TuiNotifications::new(true);
        canceled.seed(&active, None, start);
        assert!(!canceled.state_changed(
            previous_turn(&active),
            &interrupting,
            None,
            start + Duration::from_secs(1)
        ));
        assert!(!canceled.state_changed(
            previous_turn(&interrupting),
            &interrupted,
            None,
            start + Duration::from_secs(2)
        ));
    }

    #[test]
    fn actionability_suppression_can_later_alert_same_pending_approval() {
        let start = Instant::now();
        let pending = snapshot("turn", SnapshotTurnState::Active, Some("approval"), None);
        let approval = Some(ApprovalId::new("approval").unwrap());
        let mut notifications = TuiNotifications::new(true);
        notifications.seed(&pending, None, start);
        assert!(notifications.state_changed(
            previous_turn(&pending),
            &pending,
            approval.clone(),
            start + Duration::from_secs(1)
        ));
        assert!(!notifications.state_changed(
            previous_turn(&pending),
            &pending,
            approval,
            start + Duration::from_secs(2)
        ));
    }

    #[test]
    fn child_prompt_deduplication_is_independent_of_parent_snapshot_updates() {
        let mut notifications = TuiNotifications::new(true);
        let first = ApprovalId::new("child-first").unwrap();
        let second = ApprovalId::new("child-second").unwrap();
        assert!(notifications.coding_child_prompt(first.clone()));
        assert!(!notifications.coding_child_prompt(first));
        let active = snapshot("turn", SnapshotTurnState::Active, None, None);
        assert!(!notifications.state_changed(None, &active, None, Instant::now()));
        assert!(!notifications.coding_child_prompt(ApprovalId::new("child-first").unwrap()));
        assert!(notifications.coding_child_prompt(second));
    }
}
