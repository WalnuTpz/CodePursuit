use super::{
    BackgroundTaskSnapshot, InterfaceError, ItemSelector, MAX_ITEM_READ_BYTES, ProductView,
    RuntimeSnapshot, encode_snapshot,
};
use crate::view::BackgroundTaskView;
use codepursuit_protocol::{EventSequence, SessionId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::iter::Peekable;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackgroundTaskHistory {
    pub total: usize,
    pub active: Vec<ActiveBackgroundTask>,
    pub item: ItemSelector,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveBackgroundTask {
    pub task_id: String,
    pub kind: String,
    pub state: String,
    pub ready: bool,
}

impl From<&BackgroundTaskView> for BackgroundTaskSnapshot {
    fn from(task: &BackgroundTaskView) -> Self {
        Self {
            task_id: task.task_id.clone(),
            kind: task.kind.clone(),
            state: task.state.clone(),
            ready: task.ready,
            program: task.program.clone(),
            cwd: task.cwd.clone(),
            timeout_ms: task.timeout_ms,
            terminal_json: task.terminal_json.clone(),
            objective: task.objective.clone(),
            child_session_id: task.child_session_id.clone(),
            model: task.model.clone(),
            effort: task.effort.clone(),
        }
    }
}

// Pages and the summary must describe the same view, including tasks that
// settle without changing the durable event cursor.
pub(crate) fn snapshot_jsonl_for_view(
    view: &mut ProductView,
    last_event: EventSequence,
) -> Result<String, InterfaceError> {
    snapshot_with_tasks(
        &view.session_id,
        view.cursor,
        Some(last_event),
        &mut view.runtime,
        view.background_tasks
            .iter()
            .map(BackgroundTaskSnapshot::from),
    )
}

pub(super) fn snapshot_with_tasks(
    session_id: &SessionId,
    cursor: EventSequence,
    previous_event_sequence: Option<EventSequence>,
    snapshot: &mut RuntimeSnapshot,
    tasks: impl ExactSizeIterator<Item = BackgroundTaskSnapshot>,
) -> Result<String, InterfaceError> {
    let total = tasks.len();
    let mut tasks = tasks.peekable();
    snapshot.background_task_history = None;
    snapshot.background_tasks = group(&mut tasks, false)?;
    if tasks.peek().is_none() {
        match encode_snapshot(session_id, cursor, previous_event_sequence, snapshot) {
            Err(InterfaceError::MessageTooLarge) if total > 0 => {}
            result => return result,
        }
    }

    let mut active = Vec::new();
    let mut hash = Sha256::new();
    let prefix = std::mem::take(&mut snapshot.background_tasks);
    for task in prefix.into_iter().chain(tasks) {
        serde_json::to_writer(&mut hash, &task)
            .map_err(|error| InterfaceError::Json(error.to_string()))?;
        if matches!(
            task.state.as_str(),
            "starting" | "preparing" | "running" | "stop_requested"
        ) {
            active.push(ActiveBackgroundTask {
                task_id: task.task_id,
                kind: task.kind,
                state: task.state,
                ready: task.ready,
            });
        }
    }
    snapshot.background_task_history = Some(BackgroundTaskHistory {
        total,
        active,
        item: ItemSelector::BackgroundTasks {
            snapshot_id: format!("{:x}", hash.finalize()),
            start: 0,
        },
    });
    encode_snapshot(session_id, cursor, previous_event_sequence, snapshot)
}

pub(super) fn read_group(
    view: &ProductView,
    snapshot_id: &str,
    start: u64,
) -> Result<Vec<BackgroundTaskSnapshot>, InterfaceError> {
    let selector = view
        .runtime
        .background_task_history
        .as_ref()
        .map(|history| &history.item);
    if !matches!(selector, Some(ItemSelector::BackgroundTasks { snapshot_id: current, .. }) if current == snapshot_id)
    {
        return Err(InterfaceError::ItemUnavailable(
            "background tasks changed, read the latest snapshot and restart at task 0".to_owned(),
        ));
    }
    let start = usize::try_from(start).map_err(|_| InterfaceError::ItemNotFound)?;
    let tasks = view
        .background_tasks
        .get(start..)
        .filter(|tasks| !tasks.is_empty())
        .ok_or(InterfaceError::ItemNotFound)?;
    group(
        &mut tasks.iter().map(BackgroundTaskSnapshot::from).peekable(),
        true,
    )
}

// Count the encoded array including delimiters. A large single task can still
// be read using the existing UTF-8 byte offsets of command.read_item.
fn group(
    tasks: &mut Peekable<impl Iterator<Item = BackgroundTaskSnapshot>>,
    allow_large_first: bool,
) -> Result<Vec<BackgroundTaskSnapshot>, InterfaceError> {
    let mut group = Vec::new();
    let mut bytes = 2;
    while let Some(task) = tasks.peek() {
        let encoded =
            serde_json::to_vec(task).map_err(|error| InterfaceError::Json(error.to_string()))?;
        bytes += encoded.len() + usize::from(!group.is_empty());
        if bytes > MAX_ITEM_READ_BYTES {
            if allow_large_first && group.is_empty() {
                group.push(tasks.next().expect("peeked a background task"));
            }
            break;
        }
        group.push(tasks.next().expect("peeked a background task"));
    }
    Ok(group)
}
