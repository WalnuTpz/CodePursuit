use super::{ProductView, ProductViewContent, RunExit, SnapshotTurnState, tool_for_turn};
use crate::changes::VerificationCommand as Command;
use crate::changes::write_verification_history_rows;
use crate::tool_output::{is_background_verification, is_process, verification_summary};
use crate::{
    RecordedVerification, ToolView, VERIFICATION_RUN_OPERATION, VerificationFileVersionRelation,
    recorded_verifications,
};
#[cfg(test)]
use codepursuit_protocol::WorkspaceId;
use codepursuit_protocol::{CanonicalToolOutcome, EffectOutcome, TurnId};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};

fn committed_turn(view: &ProductView) -> Option<&TurnId> {
    view.runtime
        .turn
        .as_ref()
        .filter(|turn| turn.state == SnapshotTurnState::Committed)
        .map(|turn| &turn.turn_id)
}

fn launches<'a>(view: &'a ProductView, turn: &'a TurnId) -> HashSet<(&'a str, &'a str)> {
    // A steering message can be another user item in the same turn.
    view.items
        .iter()
        .rev()
        .take_while(|item| {
            !matches!(&item.content, ProductViewContent::User { turn_id, .. } if turn_id != turn)
        })
        .filter_map(|item| tool_for_turn(item, turn))
        .filter(|tool| {
            is_background_verification(tool)
                && !matches!(tool.outcome, Some(CanonicalToolOutcome::NotExecuted(_)))
        })
        .filter_map(|tool| {
            Some((
                tool.attempt_id.as_str(),
                tool.effects.first()?.effect_id.as_str(),
            ))
        })
        .collect()
}

pub(super) fn pending(view: &ProductView) -> bool {
    let Some(turn) = committed_turn(view) else {
        return false;
    };
    if view.background_tasks.is_empty() {
        return false;
    }
    let expected = launches(view, turn);
    !expected.is_empty()
        && view.background_tasks.iter().any(|task| {
            task.kind == "process"
                && task.state == "running"
                && task.timeout_ms > 0
                && task.launch.as_ref().is_some_and(|launch| {
                    expected.contains(&(launch.attempt_id.as_str(), launch.effect_id.as_str()))
                })
        })
}

pub(super) fn finish(view: &ProductView, diagnostics: &mut dyn Write) -> io::Result<RunExit> {
    let Some(turn) = committed_turn(view) else {
        return Ok(RunExit::Success);
    };
    let expected = launches(view, turn);
    if expected.is_empty() {
        return Ok(RunExit::Success);
    }

    // Build the history projection once, after shutdown, never on a wait tick.
    let checks = recorded_verifications(view);
    let mut by_launch = HashMap::new();
    for check in checks.iter().filter(|check| check.turn_id == *turn) {
        let Some(task) = &check.background else {
            continue;
        };
        let key = (task.attempt_id.as_str(), task.effect_id.as_str());
        if !expected.contains(&key) {
            continue;
        }
        if by_launch.is_empty() {
            writeln!(
                diagnostics,
                "Background verification commands for this turn (exit status only)"
            )?;
        }
        by_launch.insert(key, check);
        write_verification_history_rows(diagnostics, std::slice::from_ref(check))?;
        report_file_changes(check, diagnostics)?;
    }
    let missing = by_launch.len() != expected.len();
    if missing {
        writeln!(
            diagnostics,
            "A background verification has no confirmed task record."
        )?;
    }
    // Walk intents in order. A provider can reuse a call ID in another attempt.
    let ordered = view.items.iter().filter_map(|item| {
        let tool = tool_for_turn(item, turn)?;
        let effect = tool.effects.first()?;
        let key = (tool.attempt_id.as_str(), effect.effect_id.as_str());
        if let Some(check) = by_launch.get(&key) {
            return Some(Check::Background(check));
        }
        foreground_pass(tool).map(Check::ForegroundPass)
    });
    let result = conclusion(ordered, missing, diagnostics)?;
    if result == RunExit::ActionRequired {
        writeln!(
            diagnostics,
            "Verification is incomplete. Check the task status before rerunning with a positive timeout_ms."
        )?;
    }
    Ok(result)
}

fn report_file_changes(
    check: &RecordedVerification,
    diagnostics: &mut dyn Write,
) -> io::Result<()> {
    let Some(baseline) = &check.file_baseline else {
        if check.conclusion == "passed" {
            writeln!(diagnostics, "  No file versions recorded for this command.")?;
        }
        return Ok(());
    };
    for file in &baseline.files {
        let message = match file.before_vs_after() {
            VerificationFileVersionRelation::Same => continue,
            VerificationFileVersionRelation::Different => "changed during this check",
            VerificationFileVersionRelation::Unavailable => {
                "could not be compared across this check"
            }
        };
        writeln!(
            diagnostics,
            "  {} in {} {message}.",
            super::single_line_terminal_text(&file.path),
            super::single_line_terminal_text(file.workspace_id.as_str()),
        )?;
    }
    Ok(())
}

fn foreground_pass(tool: &ToolView) -> Option<Command> {
    if tool.operation != VERIFICATION_RUN_OPERATION || !is_process(tool) {
        return None;
    }
    let Some(CanonicalToolOutcome::Effect(effect)) = &tool.outcome else {
        return None;
    };
    if effect.outcome != EffectOutcome::Applied || is_background_verification(tool) {
        return None;
    }
    let summary = verification_summary(tool)?;
    if summary.conclusion != "passed" || summary.exit_code != Some(0) {
        return None;
    }
    serde_json::from_str(&tool.arguments).ok()
}

enum Check<'a> {
    Background(&'a RecordedVerification),
    ForegroundPass(Command),
}

fn conclusion<'a>(
    checks: impl IntoIterator<Item = Check<'a>>,
    mut incomplete: bool,
    diagnostics: &mut dyn Write,
) -> io::Result<RunExit> {
    let mut failures: HashMap<Command, &crate::RecordedBackgroundVerification> = HashMap::new();
    for check in checks {
        let check = match check {
            Check::ForegroundPass(command) => {
                if let Some(failed) = failures.remove(&command) {
                    writeln!(
                        diagnostics,
                        "  Foreground rerun passed (exit 0) for attempt={} · effect={}",
                        super::single_line_terminal_text(failed.attempt_id.as_str()),
                        super::single_line_terminal_text(failed.effect_id.as_str()),
                    )?;
                }
                continue;
            }
            Check::Background(check) => check,
        };
        let task = check
            .background
            .as_ref()
            .expect("selected background check");
        let failed = check.conclusion == "failed"
            || matches!(
                task.state.as_str(),
                "timed_out" | "failed" | "launch_failed"
            );
        if !failed && check.conclusion != "passed" {
            // A later success cannot settle a separate unfinished or cancelled task.
            incomplete = true;
            continue;
        }
        let (Some(roots), Some(root), Some(cwd)) =
            (&check.workspace_ids, &check.cwd_workspace_id, &check.cwd)
        else {
            if failed {
                return Ok(RunExit::Failed);
            }
            continue;
        };
        let command = Command {
            argv: task.argv.clone(),
            workspace_ids: roots.iter().map(|id| id.as_str().to_owned()).collect(),
            cwd_workspace_id: root.clone(),
            cwd: (cwd != ".").then(|| cwd.clone()),
        };
        if failed {
            failures.insert(command, task);
        } else {
            failures.remove(&command);
        }
    }
    Ok(if !failures.is_empty() {
        RunExit::Failed
    } else if incomplete {
        RunExit::ActionRequired
    } else {
        RunExit::Success
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RecordedBackgroundVerification;
    use codepursuit_protocol::{EffectId, ModelAttemptId, ToolCallId};

    fn background_result(checks: &[RecordedVerification], missing: bool) -> RunExit {
        conclusion(
            checks.iter().map(Check::Background),
            missing,
            &mut io::sink(),
        )
        .unwrap()
    }

    fn check(id: &str, result: &str, state: &str, code: Option<i64>) -> RecordedVerification {
        let root = WorkspaceId::new("local").unwrap();
        RecordedVerification {
            turn_id: TurnId::new("turn").unwrap(),
            tool_call_id: ToolCallId::new(id).unwrap(),
            command: "cargo test two words".into(),
            conclusion: result.into(),
            exit_code: code,
            elapsed_ms: None,
            workspace_ids: Some(vec![root.clone(), WorkspaceId::new("other").unwrap()]),
            cwd_workspace_id: Some(root),
            cwd: Some(".".into()),
            subsequent_edit: None,
            uncertain_edit: None,
            file_baseline: None,
            background: Some(RecordedBackgroundVerification {
                argv: vec!["cargo".into(), "test".into(), "two words".into()],
                task_id: Some(id.into()),
                attempt_id: ModelAttemptId::new(id).unwrap(),
                effect_id: EffectId::new(id).unwrap(),
                state: state.into(),
            }),
        }
    }

    #[test]
    fn rerun_must_match_argument_boundaries_directory_and_roots() {
        let failed = check("first", "failed", "exited", Some(7));
        let passed = check("second", "passed", "exited", Some(0));
        let after = |next| background_result(&[failed.clone(), next], false);
        assert_eq!(after(passed.clone()), RunExit::Success);
        let mut other = passed.clone();
        other.cwd = Some("subproject".into());
        assert_eq!(after(other), RunExit::Failed);
        let mut other = passed.clone();
        other.cwd_workspace_id = Some(WorkspaceId::new("other").unwrap());
        assert_eq!(after(other), RunExit::Failed);
        let mut other = passed.clone();
        other.workspace_ids.as_mut().unwrap().truncate(1);
        assert_eq!(after(other), RunExit::Failed);
        let mut other = passed.clone();
        other.background.as_mut().unwrap().argv.swap(1, 2);
        assert_eq!(after(other), RunExit::Failed);
        let mut other = passed;
        other.background.as_mut().unwrap().argv = other
            .command
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        assert_eq!(after(other), RunExit::Failed);
    }

    #[test]
    fn reruns_can_list_the_same_visible_roots_in_either_order() {
        let failed = check("first", "failed", "exited", Some(7));
        let mut passed = check("second", "passed", "exited", Some(0));
        passed.workspace_ids.as_mut().unwrap().reverse();
        assert_eq!(
            background_result(&[failed, passed], false),
            RunExit::Success
        );
    }

    #[test]
    fn foreground_success_resolves_only_an_earlier_identical_failure() {
        let failed = check("first", "failed", "exited", Some(7));
        let pass = |argv| {
            Check::ForegroundPass(
                serde_json::from_value(serde_json::json!({
                    "argv": argv, "workspace_ids": ["other", "local"],
                    "cwd_workspace_id": "local", "cwd": null
                }))
                .unwrap(),
            )
        };
        let same = || pass(serde_json::json!(["cargo", "test", "two words"]));
        let before = Check::Background(&failed);
        let mut diagnostics = Vec::new();
        assert_eq!(
            conclusion([before, same()], false, &mut diagnostics).unwrap(),
            RunExit::Success
        );
        assert!(
            String::from_utf8(diagnostics)
                .unwrap()
                .contains("Foreground rerun passed")
        );
        let result = |checks: [Check<'_>; 2]| conclusion(checks, false, &mut io::sink()).unwrap();
        let split = pass(serde_json::json!(["cargo", "test", "two", "words"]));
        assert_eq!(result([Check::Background(&failed), split]), RunExit::Failed);
        assert_eq!(
            result([same(), Check::Background(&failed)]),
            RunExit::Failed
        );
        let cancelled = check("stopped", "no conclusion", "cancelled", None);
        assert_eq!(
            result([Check::Background(&cancelled), same()]),
            RunExit::ActionRequired
        );
    }

    #[test]
    fn successful_rerun_does_not_hide_an_incomplete_task() {
        let passed = check("second", "passed", "exited", Some(0));
        for state in ["running", "cancelled", "outcome_unknown"] {
            let first = check("first", "no conclusion", state, None);
            assert_eq!(
                background_result(&[first, passed.clone()], false),
                RunExit::ActionRequired
            );
        }
        assert_eq!(background_result(&[passed], true), RunExit::ActionRequired);
    }

    #[test]
    fn reported_exit_zero_does_not_confirm_a_changed_file() {
        use crate::{RecordedVerificationFile, RecordedVerificationFileBaseline};
        use codepursuit_protocol::SessionId;
        let mut passed = check("passed", "passed", "exited", Some(0));
        let mut diagnostics = Vec::new();
        report_file_changes(&passed, &mut diagnostics).unwrap();
        assert!(
            String::from_utf8(diagnostics)
                .unwrap()
                .contains("No file versions")
        );
        let task = passed.background.as_ref().unwrap();
        let version = |value: &str| {
            Some(crate::VerificationFileObservation::ReadVersion {
                read_version: value.into(),
            })
        };
        passed.file_baseline = Some(RecordedVerificationFileBaseline {
            session_id: SessionId::new("session").unwrap(),
            attempt_id: task.attempt_id.clone(),
            effect_id: task.effect_id.clone(),
            observation_issue: None,
            files: vec![RecordedVerificationFile {
                workspace_id: WorkspaceId::new("local").unwrap(),
                path: "calculator.py".into(),
                before: version("original"),
                after: version("edited"),
            }],
        });
        let mut diagnostics = Vec::new();
        report_file_changes(&passed, &mut diagnostics).unwrap();
        assert!(
            String::from_utf8(diagnostics)
                .unwrap()
                .contains("calculator.py in local changed")
        );
        assert_eq!(background_result(&[passed], false), RunExit::Success);
    }
}
