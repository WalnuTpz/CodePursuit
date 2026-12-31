use crate::view::ReviewStateView;
use crate::{
    ApprovalView, AttemptView, BackgroundTaskView, InputAttachmentView, ProductView,
    ProductViewContent, ProviderObservationItemView, RuntimeSnapshot, TaskPlanView, ToolEffectView,
    ToolPrincipalKindView, ToolViewState,
};
use codepursuit_protocol::{
    CanonicalToolOutcome, ContextEpoch, EffectDisposition, EffectId, EffectOutcome,
    EffectToolOutcome, EffectsToolOutcome, EventSequence, LocalShellScope, ModelAttemptId,
    ReviewBranchTarget, SessionId, ToolCallId, ToolResult, ToolResultContent,
    ToolResultInjectionBoundary, ToolResultSensitivity, TurnId, WorkspaceId,
};
use codepursuit_storage::SqliteRuntimeJournal;
use serde::Serialize;

mod markdown;

pub use markdown::write_session_markdown;

pub const SESSION_EXPORT_SCHEMA_VERSION: u16 = 2;

const INCLUDED_CONTENT: &[&str] = &[
    "runtime_snapshot",
    "semantic_conversation",
    "input_attachment_metadata",
    "tool_intent_metadata",
    "redacted_tool_outcomes",
    "provider_usage_and_safe_diagnostics",
    "provider_observation_metadata",
    "task_plan",
    "direct_read_only_review",
    "local_shell_turns",
];

const OMITTED_CONTENT: &[&str] = &[
    "credentials",
    "session_descriptor",
    "provider_account_profile",
    "raw_execution_and_recovery_records",
    "cas_blob_bytes",
    "provider_native_state",
    "provider_observation_text",
    "sensitive_tool_result_payloads",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionExport {
    pub schema_version: u16,
    pub session_id: SessionId,
    pub cursor: EventSequence,
    pub runtime: RuntimeSnapshot,
    pub current_attempt: Option<AttemptView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub previous_provider_retries: Vec<AttemptView>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub background_tasks: Vec<BackgroundTaskView>,
    pub ledger_entries: u64,
    pub items: Vec<SessionExportItem>,
    pub plan: Option<TaskPlanView>,
    pub disclosure: SessionExportDisclosure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SessionExportDisclosure {
    pub redacted: bool,
    pub included: &'static [&'static str],
    pub omitted: &'static [&'static str],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionExportItem {
    pub ledger_index: u64,
    pub updated_at: u64,
    pub content: SessionExportContent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum SessionExportContent {
    User {
        turn_id: TurnId,
        text: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<InputAttachmentView>,
    },
    Assistant {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        assistant_item_id: codepursuit_protocol::AssistantItemId,
        text: String,
    },
    ProviderObservation {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        items: Vec<ProviderObservationItemView>,
        omitted_items: usize,
        omitted_bytes: usize,
    },
    Tool(Box<SessionExportTool>),
    ToolRejected {
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        operation: String,
        arguments: String,
        message: String,
    },
    ContextSummary {
        context_epoch: ContextEpoch,
        covered_ledger_entries: u64,
        text: String,
    },
    Review(Box<SessionExportReview>),
    LocalShell {
        turn_id: TurnId,
        command: String,
        scope: LocalShellScope,
        outcome: Option<EffectOutcome>,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<ToolResult>,
        result_omitted: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionExportReview {
    pub turn_id: TurnId,
    pub workspace_id: WorkspaceId,
    pub target: String,
    pub task: String,
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<ReviewBranchTarget>,
    pub selected_paths: Vec<String>,
    pub child_session_id: SessionId,
    pub provider: String,
    pub model: String,
    pub state: ReviewStateView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionExportTool {
    pub turn_id: TurnId,
    pub attempt_id: ModelAttemptId,
    pub tool_call_id: ToolCallId,
    pub intent_digest: String,
    pub principal_kind: ToolPrincipalKindView,
    pub principal_id: String,
    pub operation: String,
    pub arguments: String,
    pub resources: Vec<String>,
    pub egress_destinations: Vec<String>,
    pub effects: Vec<ToolEffectView>,
    pub approval: Option<ApprovalView>,
    pub state: ToolViewState,
    pub outcome: Option<CanonicalToolOutcome>,
    pub redacted_results: Vec<RedactedToolResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RedactedToolResult {
    pub effect_id: EffectId,
    pub sensitivity: ToolResultSensitivity,
    pub injection_boundary: ToolResultInjectionBoundary,
    pub content_kind: ToolResultContentKind,
    pub byte_length: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultContentKind {
    Text,
    Json,
}

pub fn export_session(journal: &SqliteRuntimeJournal) -> SessionExport {
    let view = ProductView::from_journal(journal);
    let items = view.items.iter().map(export_item).collect();
    SessionExport {
        schema_version: SESSION_EXPORT_SCHEMA_VERSION,
        session_id: view.session_id,
        cursor: view.cursor,
        runtime: view.runtime,
        current_attempt: view.current_attempt,
        previous_provider_retries: view.previous_provider_retries,
        background_tasks: view.background_tasks,
        ledger_entries: view.ledger_entries as u64,
        items,
        plan: view.plan,
        disclosure: SessionExportDisclosure {
            redacted: true,
            included: INCLUDED_CONTENT,
            omitted: OMITTED_CONTENT,
        },
    }
}

fn export_item(item: &crate::ProductViewItem) -> SessionExportItem {
    let content = match &item.content {
        ProductViewContent::User {
            turn_id,
            text,
            attachments,
        } => SessionExportContent::User {
            turn_id: turn_id.clone(),
            text: text.clone(),
            attachments: attachments.clone(),
        },
        ProductViewContent::Assistant {
            turn_id,
            attempt_id,
            assistant_item_id,
            text,
        } => SessionExportContent::Assistant {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            assistant_item_id: assistant_item_id.clone(),
            text: text.clone(),
        },
        ProductViewContent::ProviderObservation {
            turn_id,
            attempt_id,
            items,
            omitted_items,
            omitted_bytes,
        } => SessionExportContent::ProviderObservation {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            items: items.clone(),
            omitted_items: *omitted_items,
            omitted_bytes: *omitted_bytes,
        },
        ProductViewContent::Tool(tool) => {
            let (outcome, redacted_results) = tool
                .outcome
                .as_ref()
                .map(redact_tool_outcome)
                .map_or((None, Vec::new()), |(outcome, results)| {
                    (Some(outcome), results)
                });
            SessionExportContent::Tool(Box::new(SessionExportTool {
                turn_id: tool.turn_id.clone(),
                attempt_id: tool.attempt_id.clone(),
                tool_call_id: tool.tool_call_id.clone(),
                intent_digest: tool.intent_digest.clone(),
                principal_kind: tool.principal_kind,
                principal_id: tool.principal_id.clone(),
                operation: tool.operation.clone(),
                arguments: tool.arguments.clone(),
                resources: tool.resources.clone(),
                egress_destinations: tool.egress_destinations.clone(),
                effects: tool.effects.clone(),
                approval: tool.approval.clone(),
                state: tool.state,
                outcome,
                redacted_results,
            }))
        }
        ProductViewContent::ToolRejected {
            turn_id,
            attempt_id,
            tool_call_id,
            operation,
            arguments,
            message,
        } => SessionExportContent::ToolRejected {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            operation: operation.clone(),
            arguments: arguments.clone(),
            message: message.clone(),
        },
        ProductViewContent::ContextSummary {
            context_epoch,
            covered_ledger_entries,
            text,
            ..
        } => SessionExportContent::ContextSummary {
            context_epoch: *context_epoch,
            covered_ledger_entries: *covered_ledger_entries,
            text: text.clone(),
        },
        ProductViewContent::Review(review) => {
            SessionExportContent::Review(Box::new(SessionExportReview {
                turn_id: review.turn_id.clone(),
                workspace_id: review.workspace_id.clone(),
                target: review.target.clone(),
                task: review.task.clone(),
                scope: review.scope.clone(),
                resolved_base: review.resolved_base.clone(),
                resolved_head: review.resolved_head.clone(),
                branch: review.branch.clone(),
                selected_paths: review.selected_paths.clone(),
                child_session_id: review.child_session_id.clone(),
                provider: review.provider.clone(),
                model: review.model.clone(),
                state: review.state,
                result: review.result.clone(),
            }))
        }
        ProductViewContent::LocalShell(shell) => {
            let result_omitted = shell
                .result
                .as_ref()
                .is_some_and(|result| result.sensitivity() == ToolResultSensitivity::Sensitive);
            SessionExportContent::LocalShell {
                turn_id: shell.turn_id.clone(),
                command: shell.command.clone(),
                scope: shell.scope,
                outcome: shell.outcome,
                result: shell
                    .result
                    .as_ref()
                    .filter(|result| result.sensitivity() != ToolResultSensitivity::Sensitive)
                    .cloned(),
                result_omitted,
            }
        }
    };
    SessionExportItem {
        ledger_index: item.ledger_index,
        updated_at: item.updated_at,
        content,
    }
}

fn redact_tool_outcome(
    outcome: &CanonicalToolOutcome,
) -> (CanonicalToolOutcome, Vec<RedactedToolResult>) {
    let mut redacted = Vec::new();
    let outcome = match outcome {
        CanonicalToolOutcome::Effect(effect) => {
            CanonicalToolOutcome::Effect(redact_effect(effect, &mut redacted))
        }
        CanonicalToolOutcome::Effects(effects) => {
            let effects = effects
                .effects()
                .iter()
                .map(|effect| match effect {
                    EffectDisposition::Observed(effect) => {
                        EffectDisposition::Observed(redact_effect(effect, &mut redacted))
                    }
                    EffectDisposition::NotExecuted(effect) => {
                        EffectDisposition::NotExecuted(effect.clone())
                    }
                })
                .collect();
            CanonicalToolOutcome::Effects(
                EffectsToolOutcome::new(effects)
                    .expect("redacting result payloads preserves effect disposition order"),
            )
        }
        CanonicalToolOutcome::NotExecuted(outcome) => {
            CanonicalToolOutcome::NotExecuted(outcome.clone())
        }
    };
    (outcome, redacted)
}

fn redact_effect(
    effect: &EffectToolOutcome,
    redacted: &mut Vec<RedactedToolResult>,
) -> EffectToolOutcome {
    EffectToolOutcome {
        effect_id: effect.effect_id.clone(),
        outcome: effect.outcome,
        result: effect
            .result
            .as_ref()
            .and_then(|result| export_tool_result(&effect.effect_id, result, redacted)),
    }
}

fn export_tool_result(
    effect_id: &EffectId,
    result: &ToolResult,
    redacted: &mut Vec<RedactedToolResult>,
) -> Option<ToolResult> {
    if result.sensitivity() != ToolResultSensitivity::Sensitive {
        return Some(result.clone());
    }
    redacted.push(RedactedToolResult {
        effect_id: effect_id.clone(),
        sensitivity: result.sensitivity(),
        injection_boundary: result.injection_boundary(),
        content_kind: match result.content() {
            ToolResultContent::Text(_) => ToolResultContentKind::Text,
            ToolResultContent::Json(_) => ToolResultContentKind::Json,
        },
        byte_length: result.len() as u64,
    });
    None
}

#[cfg(test)]
mod local_shell_export_tests {
    use super::*;

    fn item(result: Option<ToolResult>) -> crate::ProductViewItem {
        crate::ProductViewItem {
            ledger_index: 3,
            updated_at: 4,
            content: ProductViewContent::LocalShell(Box::new(crate::view::LocalShellView {
                turn_id: TurnId::new("export-shell-turn").unwrap(),
                command: "printf shell-output".to_owned(),
                scope: LocalShellScope::Workspace,
                outcome: Some(EffectOutcome::Applied),
                result,
            })),
        }
    }

    #[test]
    fn local_shell_export_keeps_turn_facts_and_omits_sensitive_result_body() {
        let sensitive = ToolResult::json(
            r#"{"stdout":"secret shell output"}"#.to_owned(),
            ToolResultSensitivity::Sensitive,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let exported = export_item(&item(Some(sensitive)));
        let SessionExportContent::LocalShell {
            turn_id,
            command,
            scope,
            outcome,
            result,
            result_omitted,
        } = exported.content
        else {
            panic!("local shell history exports as a local shell record")
        };
        assert_eq!(turn_id.as_str(), "export-shell-turn");
        assert_eq!(command, "printf shell-output");
        assert_eq!(scope, LocalShellScope::Workspace);
        assert_eq!(outcome, Some(EffectOutcome::Applied));
        assert!(result.is_none());
        assert!(result_omitted);

        let ordinary = ToolResult::json(
            r#"{"stdout":"visible output"}"#.to_owned(),
            ToolResultSensitivity::Workspace,
            ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let SessionExportContent::LocalShell {
            result,
            result_omitted,
            ..
        } = export_item(&item(Some(ordinary))).content
        else {
            unreachable!()
        };
        assert_eq!(
            result.unwrap().content().as_str(),
            r#"{"stdout":"visible output"}"#
        );
        assert!(!result_omitted);
    }
}
