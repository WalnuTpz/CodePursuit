use super::*;
use crate::changes::{RecordedVerificationCall, VerificationCommand};
use crate::coding_child::{self, CODING_OPERATION, CodingChildLaunchBinding};
use crate::terminal_text::single_line_terminal_text;
use codepursuit_protocol::CanonicalToolOutcome;
use std::collections::HashSet;

type CheckIds<'a> = HashSet<(&'a TurnId, &'a ModelAttemptId, &'a ToolCallId)>;

pub(crate) struct GoalReportBinding {
    pub store: SessionGoalStore,
    pub session_id: SessionId,
    pub context: GoalRequestContext,
    verification: Result<GoalCompletion, String>,
}

struct GoalCompletion {
    summary: String,
    selected: Vec<SharedFile>,
}

struct SharedFile {
    root: Arc<ManagedWorkspace>,
    path: WorkspaceRelativePathV1,
    version: String,
}

impl GoalReportBinding {
    pub(crate) fn completion(&self) -> Result<&str, String> {
        let completion = self.verification.as_ref().map_err(Clone::clone)?;
        // A child can edit its own inputs between the check and the handoff.
        // Only a complete report needs the current versions, never status or replay.
        for file in &completion.selected {
            let current = file.root.read_file_metadata(&file.path).map_err(|error| format!(
                "Goal remains active. Cannot compare a shared child input ({error}). Rerun verification.run in the parent workspace or report blocked."
            ))?;
            if current.read_version() != file.version {
                return Err(format!(
                    "Goal remains active. An edit changed a selected file ({}:{}) since the shared child check. Rerun the same verification.run in the parent workspace.",
                    file.root.binding().workspace_id().as_str(),
                    file.path.as_str()
                ));
            }
        }
        Ok(&completion.summary)
    }
}

const NO_PARENT_CHECKS: &str = "No parent verification.run or after_edit results recorded.";
const NO_CHECKS: &str = "No verification.run or after_edit results recorded for this Goal.";

fn check_line(call: &RecordedVerificationCall<'_>) -> String {
    let tool = call.tool;
    let (kind, subject) = if crate::tool_output::is_hook(tool) {
        ("after_edit", tool.principal_id.clone())
    } else {
        (
            "verification.run",
            crate::tool_output::approval_action_summary(tool),
        )
    };
    let record = &call.record;
    let exit = record
        .exit_code
        .map_or_else(String::new, |code| format!(" (exit {code})"));
    let location = match (&record.cwd_workspace_id, &record.cwd) {
        (Some(id), Some(cwd)) => {
            let mut location = format!(" · {}:{cwd}", id.as_str());
            if let Some(roots) = &record.workspace_ids
                && roots.len() > 1
            {
                location.push_str(&format!(
                    " · roots [{}]",
                    roots
                        .iter()
                        .map(WorkspaceId::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                ));
            }
            location
        }
        _ => String::new(),
    };
    single_line_terminal_text(&format!(
        "{kind} {}{exit} · {subject}{location}",
        record.conclusion
    ))
}

fn in_goal(checks: &CheckIds<'_>, tool: &crate::ToolView) -> bool {
    checks.contains(&(&tool.turn_id, &tool.attempt_id, &tool.tool_call_id))
}

struct CompletionCheck {
    // Shared checks have the handoff's position and the child's original check order.
    position: (u64, usize),
    command: VerificationCommand,
    passed: bool,
    issue: Option<String>,
    latest_selected_edit: Option<(u64, ToolCallId)>,
    selected: Vec<SharedFile>,
}

fn require_current_checks(mut checks: Vec<CompletionCheck>) -> Result<Vec<SharedFile>, String> {
    // A later pass supersedes an earlier failure in either session. Keep each
    // selection in scope even if the rerun requested a different baseline.
    checks.sort_unstable_by_key(|check| std::cmp::Reverse(check.position));
    let mut passed = HashMap::new();
    let mut selected = Vec::new();
    for check in checks {
        let latest = passed.get(&check.command).copied();
        if latest.is_none() {
            if let Some(issue) = check.issue {
                return Err(issue);
            }
            if check.passed {
                passed.insert(check.command, check.position.0);
                selected.extend(check.selected);
            }
        }
        if let Some((position, edit)) = check.latest_selected_edit
            && let Some(requested) = latest.or(check.passed.then_some(check.position.0))
            && position > requested
        {
            return Err(format!(
                "Goal remains active. Managed edit {} changed a selected file after verification.run was requested. Rerun the same check on the current files before reporting completion.",
                edit.as_str()
            ));
        }
    }
    Ok(selected)
}

#[derive(Default)]
struct ChildChecks {
    shared: Vec<String>,
    isolated: Vec<String>,
    checks: Vec<CompletionCheck>,
    unavailable: Option<String>,
}

fn coding_handoff(
    view: &crate::ProductView,
    tool: &crate::ToolView,
) -> Option<(bool, serde_json::Value)> {
    let CanonicalToolOutcome::Effect(effect) = tool.outcome.as_ref()? else {
        return None;
    };
    let result = effect.result.as_ref()?;
    if result.sensitivity() == ToolResultSensitivity::Sensitive {
        return None;
    }
    let ToolResultContent::Json(content) = result.content() else {
        return None;
    };
    let arguments: serde_json::Value =
        serde_json::from_str(&tool.arguments).expect("canonical coding arguments");
    let isolated = arguments["background"] == true;
    let content = if isolated {
        view.background_tasks
            .iter()
            .find(|task| {
                task.kind == "coding"
                    && task.launch.as_ref().is_some_and(|launch| {
                        launch.attempt_id == tool.attempt_id.as_str()
                            && launch.effect_id == effect.effect_id.as_str()
                    })
            })?
            .terminal_json
            .as_deref()?
    } else {
        content.as_str()
    };
    Some((
        isolated,
        serde_json::from_str(content).expect("recorded coding result is JSON"),
    ))
}

fn original_check_result(check: &codepursuit_storage::CodingCheckRecord) -> serde_json::Value {
    let mut result = match check.result.as_ref().map(|result| result.content()) {
        Some(ToolResultContent::Json(json)) => {
            serde_json::from_str(json).expect("canonical check result")
        }
        _ => serde_json::json!({}),
    };
    result["phase"] = format!("{:?}", check.phase).into();
    result
}

impl SessionRuntime {
    // Handoffs omit argv and cwd, and may only contain the first few checks.
    // Read the specific check inside the original invocation's observed boundary.
    fn shared_check_record(
        &self,
        tool: &crate::ToolView,
        child: &str,
        end: Option<u64>,
        index: usize,
    ) -> Result<codepursuit_storage::CodingCheckRecord, String> {
        let child =
            coding_child::canonical_coding_child_session_id(child).map_err(|e| e.to_string())?;
        let binding = CodingChildLaunchBinding {
            parent_session_id: self.projection().session_id().clone(),
            parent_turn_id: tool.turn_id.clone(),
            parent_attempt_id: tool.attempt_id.clone(),
            parent_tool_call_id: tool.tool_call_id.clone(),
            parent_intent_digest: IntentDigest::new(tool.intent_digest.clone())
                .map_err(|e| e.to_string())?,
            parent_effect_id: tool.effects[0].effect_id.clone(),
        };
        let database = crate::child_data::root(
            self.database_path(),
            codepursuit_storage::DeleteChildKind::Coding,
        )
        .join(format!(
            "{}.db",
            coding_child::coding_child_identity_from_id(&child)
        ));
        let record = codepursuit_storage::read_coding_check_record(
            database,
            codepursuit_storage::CodingCheckRecordRequest {
                child_session: &child,
                start_command: &coding_child::coding_child_start_command_id(&child, &binding),
                expected_turn: &coding_child::coding_child_turn_id(&child, &binding),
                observed_end_sequence: EventSequence(
                    end.ok_or("missing child observation boundary")?,
                ),
                check_index: index as u64,
            },
        )
        .map_err(|error| match error {
            SqliteJournalError::DatabaseNotFound { .. } => "child database is missing".to_owned(),
            error => error.to_string(),
        })?;
        coding_child::validate_coding_child_grant(
            &child,
            &binding.parent_session_id,
            &record.descriptor,
        )
        .map_err(|e| e.to_string())?;
        Ok(record)
    }

    fn shared_inputs(
        &self,
        files: &serde_json::Value,
        versions: &serde_json::Value,
    ) -> Result<Vec<SharedFile>, String> {
        let mut selected = Vec::new();
        for (i, file) in files.as_array().into_iter().flatten().enumerate() {
            let id: WorkspaceId = serde_json::from_value(file["workspace_id"].clone())
                .expect("canonical baseline workspace");
            let path = WorkspaceRelativePathV1::new(
                file["path"]
                    .as_str()
                    .expect("canonical baseline path")
                    .to_owned(),
            )
            .expect("canonical baseline path");
            let root = self
                .workspace_handle_by_id(&id)
                .ok_or("workspace is unavailable")?;
            self.journal
                .verify_workspace_root_binding(root.binding())
                .map_err(|error| error.to_string())?;
            let version = versions[i]["after"]["read_version"]
                .as_str()
                .ok_or("missing file version after verification")?;
            if versions[i]["before"]["read_version"]
                .as_str()
                .is_some_and(|before| before != version)
            {
                return Err("a selected file changed during verification".to_owned());
            }
            selected.push(SharedFile {
                root,
                path,
                version: version.to_owned(),
            });
        }
        Ok(selected)
    }

    // An Applied coding call means the child returned, even if its checks failed.
    fn child_checks(
        &self,
        view: &crate::ProductView,
        checks: &CheckIds<'_>,
        edits: &crate::changes::VerificationIndex<'_>,
        report_at: Option<u64>,
    ) -> ChildChecks {
        let mut children = ChildChecks::default();
        for item in &view.items {
            let crate::ProductViewContent::Tool(tool) = &item.content else {
                continue;
            };
            if tool.operation != CODING_OPERATION
                || report_at.is_some_and(|end| item.updated_at >= end)
                || !in_goal(checks, tool)
            {
                continue;
            }
            let Some((isolated, handoff)) = coding_handoff(view, tool) else {
                continue;
            };
            let Some(records) = handoff["verification"].as_array() else {
                continue;
            };
            let Some(child) = handoff["child_session_id"].as_str() else {
                continue;
            };
            let scope = if isolated { "Isolated" } else { "Shared" };
            let end = handoff["verification_source"]["observed_end_sequence"].as_u64();
            let total = handoff["verification_records_total"]
                .as_u64()
                .unwrap_or(records.len() as u64) as usize;
            let call = single_line_terminal_text(tool.tool_call_id.as_str());
            for index in 0..total {
                let source = format!("{child} · {call} check {index}");
                let read = || self.shared_check_record(tool, child, end, index);
                let mut original = None;
                let extra;
                let record = if let Some(record) = records.get(index) {
                    record
                } else {
                    // Isolated candidates are never evidence for the parent.
                    if isolated {
                        children.isolated.push(format!(
                            "Isolated child {child} · {call} returned {} of {total} checks. Inspect the original task for the rest.", records.len()
                        ));
                        break;
                    }
                    let check = match read() {
                        Ok(check) => check,
                        Err(error) => {
                            let line =
                                format!("Shared child check unavailable · {source} · {error}");
                            children.unavailable = Some(line.clone());
                            children.shared.push(line);
                            break;
                        }
                    };
                    extra = original_check_result(&check);
                    original = Some(check);
                    &extra
                };
                let code = record["exit_code"].as_i64();
                let failed = record["conclusion"] == "failed"
                    || code.is_some_and(|code| code != 0)
                    || matches!(
                        record["phase"].as_str(),
                        Some("OutcomeRecorded(Failed)" | "OutcomeRecorded(TimedOut)")
                    );
                let passed = record["conclusion"] == "passed" && code == Some(0);
                let verdict = if failed {
                    "failed"
                } else if passed {
                    "passed"
                } else {
                    "inconclusive"
                };
                let exit = code.map_or_else(String::new, |code| format!(" (exit {code})"));
                let line = format!("{scope} child verification.run {verdict}{exit} · {source}");
                if isolated {
                    children.isolated.push(line);
                    continue;
                }
                children.shared.push(line.clone());
                if report_at.is_some() || !(failed || passed) {
                    continue;
                }
                let check = match original.map_or_else(read, Ok) {
                    Ok(check) => check,
                    Err(error) => {
                        // An unidentifiable pass cannot clear a previous failure.
                        if failed
                            || record["baseline_omitted"] == true
                            || record["baseline_files"].is_array()
                        {
                            children.unavailable =
                                Some(format!("{line}. Cannot identify the command ({error})."));
                        }
                        continue;
                    }
                };
                let arguments: serde_json::Value =
                    serde_json::from_str(check.intent.normalized_arguments())
                        .expect("canonical verification arguments");
                let latest_selected_edit =
                    arguments["baseline_files"].as_array().and_then(|files| {
                        edits
                            .latest_selected(files.iter().filter_map(|file| {
                                Some((file["workspace_id"].as_str()?, file["path"].as_str()?))
                            }))
                            .map(|(at, id)| (at, id.clone()))
                    });
                let selected = if failed {
                    Err(format!(
                        "Goal remains active. {line}. Use agent.coding.check.read with check_index {index} to inspect the command. Fix the problem and rerun verification.run with the same arguments, workspace roots and directory. If the failure is expected or cannot be resolved, report blocked."
                    ))
                } else {
                    let full;
                    let versions = if record["baseline_omitted"] == true {
                        full = original_check_result(&check);
                        &full["file_versions"]
                    } else {
                        &record["file_versions"]
                    };
                    self.shared_inputs(&arguments["baseline_files"], versions).map_err(|error| format!(
                        "Goal remains active. Cannot confirm shared child verification.run ({source}): {error}. Rerun the same check in the parent workspace or report blocked."
                    ))
                };
                let (selected, issue) = match selected {
                    Ok(files) => (files, None),
                    Err(issue) => (Vec::new(), Some(issue)),
                };
                children.checks.push(CompletionCheck {
                    position: (item.updated_at, index),
                    command: serde_json::from_value(arguments)
                        .expect("canonical verification command"),
                    passed,
                    issue,
                    latest_selected_edit,
                    selected,
                });
            }
        }
        children
    }

    // Automatic continuation can be checked more than once, e.g. after compaction.
    // Count accepted turns from the ledger, never preflight calls.
    pub(super) fn goal_reply_pause_reason(&self) -> Option<&'static str> {
        let mut reply = Vec::new();
        let mut previous = None;
        let mut same = true;
        let mut turns = 0;
        for entry in self.journal.ledger()[self.goal_activation_start..]
            .iter()
            .rev()
        {
            match entry {
                SemanticLedgerEntry::UserInputAccepted {
                    source: TurnInputSource::User,
                    ..
                }
                | SemanticLedgerEntry::CanonicalToolIntentRecorded { .. }
                | SemanticLedgerEntry::ToolProposalRejected { .. } => return None,
                SemanticLedgerEntry::FinalAssistantItemCommitted { text, .. }
                    if !text.trim().is_empty() =>
                {
                    reply.push(text.trim())
                }
                SemanticLedgerEntry::UserInputAccepted {
                    source: TurnInputSource::Goal,
                    ..
                } => {
                    if reply.is_empty() {
                        return None;
                    }
                    turns += 1;
                    same &= previous.as_ref().is_none_or(|prior| prior == &reply);
                    if turns == 3 && same {
                        return Some(
                            "The Goal returned the same reply for three consecutive turns without a tool call. Review the replies, add guidance if needed, then resume explicitly.",
                        );
                    }
                    if turns == 5 {
                        return Some(
                            "The Goal produced only text for five consecutive turns. Review the replies and use /goal resume to continue.",
                        );
                    }
                    previous = Some(std::mem::take(&mut reply));
                }
                _ => {}
            }
        }
        None
    }

    pub(crate) fn goal_report_binding(
        &self,
    ) -> Result<Option<GoalReportBinding>, SessionRuntimeError> {
        let Some(context) = self.goal_request_context()? else {
            return Ok(None);
        };
        if context.accepted_turn_id.is_none() {
            return Ok(None);
        }
        let start = self
            .goal_store
            .created_after_revision(self.projection().session_id(), context.generation)?;
        Ok(Some(GoalReportBinding {
            store: self.goal_store.clone(),
            session_id: self.projection().session_id().clone(),
            context,
            verification: self.goal_completion_check(start),
        }))
    }

    fn goal_completion_check(
        &self,
        start: codepursuit_protocol::Revision,
    ) -> Result<GoalCompletion, String> {
        if let Some(attempt) = self
            .projection()
            .current_turn()
            .and_then(|turn| turn.attempts().last())
        {
            for call in attempt.tool_calls() {
                let name = call.proposal().name();
                if name == crate::VERIFICATION_RUN_OPERATION && call.committed_outcome().is_none() {
                    return Err("Goal remains active. Wait for the pending verification.run result and review it before reporting completion.".to_owned());
                }
                if name == CODING_OPERATION && call.committed_outcome().is_none() {
                    return Err("Goal remains active. Review the pending coding child result before reporting completion.".to_owned());
                }
                // Hooks are scheduled only after all model calls have settled.
                if matches!(
                    name,
                    crate::WORKSPACE_WRITE_OPERATION
                        | crate::WORKSPACE_PATCH_OPERATION
                        | crate::WORKSPACE_DELETE_OPERATION
                        | crate::WORKSPACE_MOVE_OPERATION
                        | crate::coding_child::CODING_INTEGRATE_OPERATION
                ) {
                    return Err("Goal remains active. Report completion in a separate response after the edits and any after_edit checks have settled. Review the results and rerun affected checks first.".to_owned());
                }
            }
        }
        let checks = self.goal_check_ids(start);
        if checks.is_empty() {
            return Ok(GoalCompletion {
                summary: NO_CHECKS.to_owned(),
                selected: Vec::new(),
            });
        }
        let view = self.product_view();
        // A hook can fail before it returns output. Inspect its committed state
        // even if there is no verification summary to display.
        let mut hooks = HashSet::new();
        for item in view.items.iter().rev() {
            if let crate::ProductViewContent::Tool(tool) = &item.content
                && crate::tool_output::is_hook(tool)
                && in_goal(&checks, tool)
                && hooks.insert(tool.principal_id.as_str())
                && tool.state != crate::ToolViewState::Succeeded
            {
                return Err(format!(
                    "Goal remains active. The latest after_edit check {:?} did not pass (call {}). Review its result and correct the files so the check runs again. If that is not possible, report blocked.",
                    tool.principal_id,
                    tool.tool_call_id.as_str()
                ));
            }
        }
        let edits = crate::changes::verification_index(&view);
        let children = self.child_checks(&view, &checks, &edits, None);
        if let Some(issue) = children.unavailable {
            return Err(format!(
                "Goal remains active. {issue} Review the original child check or report blocked if the record is unavailable."
            ));
        }
        let mut results = children.checks;
        let mut recent = Vec::new();
        let mut count = 0;
        for call in crate::changes::recorded_verification_calls(&edits).rev() {
            let tool = call.tool;
            if !in_goal(&checks, tool) {
                continue;
            }
            count += 1;
            if recent.len() < 2 {
                recent.push(check_line(&call));
            }
            let record = call.record;
            if crate::tool_output::is_hook(tool) {
                continue;
            }
            let id = tool.tool_call_id.as_str();
            let task_state = record.background.as_ref().map(|task| task.state.as_str());
            if matches!(task_state, Some("running" | "starting" | "stop_requested")) {
                return Err(format!(
                    "A background verification in this Goal was still running at the last observation (call {id}). Inspect its terminal result before reporting completion."
                ));
            }
            let key: VerificationCommand = serde_json::from_str(&tool.arguments)
                .expect("canonical verification arguments include argv and working roots");
            let passed = record.conclusion == "passed" && record.exit_code == Some(0);
            let issue = if passed
                && record.file_baseline.as_ref().is_some_and(|baseline| {
                    baseline.files.iter().any(|file| {
                        file.before_vs_after() == crate::VerificationFileVersionRelation::Different
                    })
                }) {
                Some(format!(
                    "Goal remains active. A selected file changed during verification.run call {id}. Rerun the same check with stable inputs before reporting completion."
                ))
            } else if record.conclusion == "failed"
                || matches!(
                    tool.state,
                    crate::ToolViewState::Failed | crate::ToolViewState::TimedOut
                )
                || matches!(task_state, Some("timed_out" | "failed" | "launch_failed"))
            {
                Some(format!(
                    "Goal remains active. verification.run call {id} failed. Fix the issue and rerun the same check with the same arguments in the same workspace and directory. If the failure is expected or cannot be resolved, explain why and report blocked."
                ))
            } else {
                None
            };
            results.push(CompletionCheck {
                position: (call.requested_at, 0),
                command: key,
                passed,
                issue,
                selected: Vec::new(),
                latest_selected_edit: call.latest_selected_edit.map(|(at, id)| (at, id.clone())),
            });
        }
        let selected = require_current_checks(results)?;
        let has_children = !children.shared.is_empty() || !children.isolated.is_empty();
        if count > recent.len() {
            recent.push(format!("See all {count} results in /goal status."));
        }
        if count > 1 {
            recent.insert(0, "Latest checks first".to_owned());
        } else if count == 0 {
            recent.push(
                if !has_children {
                    NO_CHECKS
                } else {
                    NO_PARENT_CHECKS
                }
                .to_owned(),
            );
        }
        if has_children {
            recent.extend(children.shared.last().cloned());
            recent.extend(children.isolated.last().cloned());
            recent.push("See /goal status for child check history.".to_owned());
        }
        Ok(GoalCompletion {
            summary: recent.join("\n"),
            selected,
        })
    }

    pub(super) fn goal_report_details(
        &self,
        goal: &SessionGoal,
    ) -> Result<Vec<String>, SessionRuntimeError> {
        let start = self
            .goal_store
            .created_after_revision(self.projection().session_id(), goal.generation)?;
        let checks = self.goal_check_ids(start);
        let mut lines = vec![
            if goal.status == GoalStatus::Complete {
                crate::tool_output::GOAL_COMPLETION_NOTICE
            } else {
                "Agent reported blocked."
            }
            .to_owned(),
        ];
        if let Some(reason) = &goal.reason {
            lines.push(format!(
                "Agent reason: {}",
                single_line_terminal_text(reason)
            ));
        }
        if !checks.is_empty() {
            let view = self.product_view();
            // A later user request can run more checks, even in the same session.
            let report = view.items.iter().rev().find(|item| {
                matches!(&item.content,
                    crate::ProductViewContent::Tool(tool)
                        if Some(&tool.turn_id) == goal.accepted_turn_id.as_ref()
                        && tool.principal_kind == crate::ToolPrincipalKindView::Builtin
                        && tool.principal_id == BUILTIN_TOOL_PRINCIPAL_ID_V1
                        && tool.operation == GOAL_REPORT_OPERATION
                        && tool.state == crate::ToolViewState::Succeeded
                )
            });
            let Some(report) = report else {
                lines.push(
                    "Check history at report time is unavailable. Review /changes.".to_owned(),
                );
                return Ok(lines);
            };
            let edits = crate::changes::verification_index(&view);
            let children = self.child_checks(&view, &checks, &edits, Some(report.updated_at));
            let mut calls = crate::changes::recorded_verification_calls(&edits)
                .rev()
                .filter(|call| call.requested_at < report.updated_at && in_goal(&checks, call.tool))
                .peekable();
            if calls.peek().is_some() {
                lines.push("Parent checks at report time (newest first)".to_owned());
                lines.extend(calls.map(|call| check_line(&call)));
            } else if !children.shared.is_empty() || !children.isolated.is_empty() {
                lines.push(NO_PARENT_CHECKS.to_owned());
            } else {
                lines.push(NO_CHECKS.to_owned());
            }
            if !children.shared.is_empty() {
                lines.push(
                    "Shared child checks at report time (newest invocation first)".to_owned(),
                );
                lines.extend(children.shared.into_iter().rev());
            }
            if !children.isolated.is_empty() {
                lines.push("Current candidate results (may differ from report time)".to_owned());
                lines.extend(children.isolated.into_iter().rev());
            }
            return Ok(lines);
        }
        lines.push(NO_CHECKS.to_owned());
        Ok(lines)
    }

    // Only checks recorded since this Goal started count. An arbitrary
    // process exit can be intentional and is not a verification result.
    fn goal_check_ids(&self, start: codepursuit_protocol::Revision) -> CheckIds<'_> {
        self.records()
            .iter()
            .rev()
            .take_while(|tx| tx.next_revision().0 > start.0)
            .flat_map(|tx| tx.ledger())
            .filter_map(|entry| match entry {
                SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id,
                    attempt_id,
                    tool_call_id,
                    intent,
                    ..
                } if intent.principal().kind() == ToolPrincipalKind::Hook
                    || (intent.normalized_operation() == CODING_OPERATION
                        && intent.principal().kind() == ToolPrincipalKind::RuntimeSubagent
                        && intent.principal().id() == "coding")
                    || (intent.normalized_operation() == crate::VERIFICATION_RUN_OPERATION
                        && intent.principal().kind() == ToolPrincipalKind::Builtin
                        && intent.principal().id() == BUILTIN_TOOL_PRINCIPAL_ID_V1) =>
                {
                    Some((turn_id, attempt_id, tool_call_id))
                }
                _ => None,
            })
            .collect()
    }
}
