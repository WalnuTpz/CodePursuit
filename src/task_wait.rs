use crate::SessionRuntime;
use crate::session::SessionRuntimeError;
use crate::terminal_text::terminal_text;
use crate::tools::MAX_PROCESS_TASK_STATUS_WAIT_MILLISECONDS;
use codepursuit_storage::SqliteJournalError;
use std::io;
use std::time::{Duration, Instant};

const OBSERVATION_INTERVAL: Duration = Duration::from_millis(50);
const USAGE: &str = "Usage: /tasks wait TASK_ID [WAIT_MS] (0–30000 ms)";

#[derive(Default)]
pub(crate) struct LocalTaskWait {
    pending: Option<PendingWait>,
}

struct PendingWait {
    task_id: String,
    deadline: Instant,
    next_check: Instant,
}

struct TaskState {
    state: &'static str,
    terminal: bool,
    exit_code: Option<Option<i64>>,
}

pub(crate) struct TaskWaitUpdate {
    pub(crate) message: Option<String>,
    pub(crate) tasks_changed: bool,
    pub(crate) observation_complete: bool,
}

impl LocalTaskWait {
    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn clear(&mut self) {
        self.pending = None;
    }

    pub(crate) fn start(
        &mut self,
        runtime: &mut SessionRuntime,
        arguments: &str,
        now: Instant,
    ) -> io::Result<TaskWaitUpdate> {
        let Some((task_id, wait_ms)) = parse_wait(arguments) else {
            return Ok(TaskWaitUpdate {
                message: Some(USAGE.to_owned()),
                tasks_changed: false,
                observation_complete: false,
            });
        };
        if let Some(pending) = &self.pending {
            return Ok(TaskWaitUpdate {
                message: Some(format!(
                    "Already waiting for {}; wait for that observation to finish.",
                    terminal_text(&pending.task_id)
                )),
                tasks_changed: false,
                observation_complete: false,
            });
        }
        let tasks_changed = runtime
            .reconcile_background_task_for_observation(task_id)
            .map_err(|error| io::Error::other(error.to_string()))?;
        let Some(state) = task_state(runtime, task_id)? else {
            return Ok(TaskWaitUpdate {
                message: Some(format!(
                    "Unknown background task: {}",
                    terminal_text(task_id)
                )),
                tasks_changed,
                observation_complete: false,
            });
        };
        if state.terminal || wait_ms == 0 {
            return Ok(TaskWaitUpdate {
                message: Some(observation_result(task_id, &state, !state.terminal)),
                tasks_changed: true,
                observation_complete: true,
            });
        }
        self.pending = Some(PendingWait {
            task_id: task_id.to_owned(),
            deadline: now + Duration::from_millis(wait_ms),
            next_check: now + OBSERVATION_INTERVAL,
        });
        Ok(TaskWaitUpdate {
            message: Some(format!(
                "Waiting for {} (up to {wait_ms} ms).",
                terminal_text(task_id)
            )),
            tasks_changed,
            observation_complete: false,
        })
    }

    pub(crate) fn poll(
        &mut self,
        runtime: &mut SessionRuntime,
        now: Instant,
    ) -> io::Result<TaskWaitUpdate> {
        let Some(pending) = self.pending.as_mut() else {
            return Ok(TaskWaitUpdate {
                message: None,
                tasks_changed: false,
                observation_complete: false,
            });
        };
        if now < pending.next_check && now < pending.deadline {
            return Ok(TaskWaitUpdate {
                message: None,
                tasks_changed: false,
                observation_complete: false,
            });
        }
        let tasks_changed = runtime
            .reconcile_background_task_for_observation(&pending.task_id)
            .map_err(|error| io::Error::other(error.to_string()))?;
        let Some(state) = task_state(runtime, &pending.task_id)? else {
            let task_id = self.pending.take().expect("wait is pending").task_id;
            return Ok(TaskWaitUpdate {
                message: Some(format!(
                    "Unknown background task: {}",
                    terminal_text(&task_id)
                )),
                tasks_changed,
                observation_complete: true,
            });
        };
        if state.terminal || now >= pending.deadline {
            let expired = !state.terminal;
            let task_id = self.pending.take().expect("wait is pending").task_id;
            return Ok(TaskWaitUpdate {
                message: Some(observation_result(&task_id, &state, expired)),
                tasks_changed: true,
                observation_complete: true,
            });
        }
        pending.next_check = now + OBSERVATION_INTERVAL;
        Ok(TaskWaitUpdate {
            message: None,
            tasks_changed,
            observation_complete: false,
        })
    }
}

fn parse_wait(arguments: &str) -> Option<(&str, u64)> {
    let mut parts = arguments.split_whitespace();
    if parts.next()? != "wait" {
        return None;
    }
    let task_id = parts.next()?;
    let wait_ms = match parts.next() {
        None => MAX_PROCESS_TASK_STATUS_WAIT_MILLISECONDS,
        Some(value) if value.bytes().all(|byte| byte.is_ascii_digit()) => {
            value.parse::<u64>().ok()?
        }
        Some(_) => return None,
    };
    (parts.next().is_none() && wait_ms <= MAX_PROCESS_TASK_STATUS_WAIT_MILLISECONDS)
        .then_some((task_id, wait_ms))
}

fn task_state(runtime: &SessionRuntime, task_id: &str) -> io::Result<Option<TaskState>> {
    if task_id.starts_with("coding-task-") {
        match runtime.background_coding_task_for_observation(task_id) {
            Ok(task) => Ok(Some(TaskState {
                state: task.state.as_str(),
                terminal: task.state.is_terminal(),
                exit_code: None,
            })),
            Err(SessionRuntimeError::Storage(
                SqliteJournalError::BackgroundCodingTaskNotFound { .. },
            )) => Ok(None),
            Err(error) => Err(io::Error::other(error.to_string())),
        }
    } else if task_id.starts_with("research-task-") {
        match runtime.background_research_task_for_observation(task_id) {
            Ok(task) => Ok(Some(TaskState {
                state: task.state.as_str(),
                terminal: task.state.is_terminal(),
                exit_code: None,
            })),
            Err(SessionRuntimeError::Storage(
                SqliteJournalError::BackgroundResearchTaskNotFound { .. },
            )) => Ok(None),
            Err(error) => Err(io::Error::other(error.to_string())),
        }
    } else {
        match runtime.background_process_task(task_id) {
            Ok(task) => {
                let exit_code = task
                    .terminal_json
                    .as_deref()
                    .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
                    .and_then(|value| match value.get("exit_code") {
                        Some(serde_json::Value::Null) => Some(None),
                        Some(value) => value.as_i64().map(Some),
                        None => None,
                    });
                Ok(Some(TaskState {
                    state: task.state.as_str(),
                    terminal: task.state.is_terminal(),
                    exit_code,
                }))
            }
            Err(SessionRuntimeError::Storage(SqliteJournalError::BackgroundTaskNotFound {
                ..
            })) => Ok(None),
            Err(error) => Err(io::Error::other(error.to_string())),
        }
    }
}

fn observation_result(task_id: &str, state: &TaskState, expired: bool) -> String {
    let suffix = if expired { "  (wait expired)" } else { "" };
    let exit = match state.exit_code {
        Some(Some(code)) => format!("  exit_code={code}"),
        Some(None) => "  exit_code=null".to_owned(),
        None => String::new(),
    };
    format!(
        "Task wait: {}  state={}{}{suffix}",
        terminal_text(task_id),
        state.state,
        exit
    )
}

#[cfg(test)]
pub(crate) fn test_running_process_task(runtime: &mut SessionRuntime) -> String {
    use codepursuit_protocol::{ModelAttemptId, ToolCallId, TurnId};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let workspace = runtime.workspace_handle();
    let attempt = ModelAttemptId::new(format!("local-wait-attempt-{id}")).unwrap();
    let intent = crate::tools::BuiltinToolPlanner::new(&workspace)
        .plan_intent(
            &attempt,
            ToolCallId::new(format!("local-wait-call-{id}")).unwrap(),
            crate::PROCESS_RUN_OPERATION,
            r#"{"argv":["/bin/true"],"background":true}"#,
        )
        .unwrap();
    let task_id = runtime
        .prepare_background_process_task(
            &TurnId::new(format!("local-wait-turn-{id}")).unwrap(),
            &attempt,
            &intent,
            intent.effects()[0].effect_id(),
        )
        .unwrap()
        .unwrap();
    runtime
        .mark_background_process_task_ready(&task_id)
        .unwrap();
    task_id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_task_wait_bounds_and_shape() {
        assert_eq!(parse_wait("wait task-1"), Some(("task-1", 30_000)));
        assert_eq!(parse_wait("wait task-1 0"), Some(("task-1", 0)));
        assert_eq!(parse_wait("wait task-1 30000"), Some(("task-1", 30_000)));
        for invalid in [
            "wait",
            "wait task-1 30001",
            "wait task-1 -1",
            "wait task-1 +1",
            "wait task-1 1.5",
            "wait task-1 1 extra",
        ] {
            assert_eq!(parse_wait(invalid), None, "{invalid}");
        }
    }
}
