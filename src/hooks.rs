use codepursuit_core::{
    MANAGED_MUTATION_OPERATION_NAME_V1, ModelAttemptState, RuntimePortError, ToolCallState,
    ToolIntent, ToolPrincipalKind, TurnState, WorkspaceRelativePathV1,
};
use codepursuit_extensions::{AfterEditHook, HookEffectExecutor, WorkspaceTrust};
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation, ProcessOutputChunk};
use codepursuit_protocol::{
    CanonicalToolOutcome, EffectDisposition, EffectId, EffectOutcome, SessionId, ToolCallId, TurnId,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

pub(crate) const AFTER_EDIT_FEEDBACK_FAILURE_LIMIT: usize = 16;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AfterEditConfig {
    id: String,
    command: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    timeout_ms: u64,
}

impl AfterEditConfig {
    pub(crate) fn build(&self) -> Result<AfterEditHook, String> {
        let cwd = self
            .cwd
            .as_ref()
            .map(|cwd| WorkspaceRelativePathV1::new(cwd.clone()))
            .transpose()
            .map_err(|error| error.to_string())?;
        AfterEditHook::new(
            self.id.clone(),
            self.command.clone(),
            cwd,
            Duration::from_millis(self.timeout_ms),
        )
        .map_err(|error| error.to_string())
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }
}

pub(crate) struct HookRegistry {
    workspace: Arc<ManagedWorkspace>,
    checks: Vec<AfterEditHook>,
}

impl HookRegistry {
    pub(crate) fn new(workspace: Arc<ManagedWorkspace>, checks: Vec<AfterEditHook>) -> Self {
        Self { workspace, checks }
    }

    pub(crate) fn plan(
        &self,
        session_id: &SessionId,
        turn_id: &TurnId,
        attempt: &ModelAttemptState,
    ) -> Result<Vec<ToolIntent>, RuntimePortError> {
        let mut edited = false;
        let mut changed_paths = BTreeSet::new();
        for call in attempt.tool_calls() {
            let Some(intent) = call.intent().filter(|intent| {
                intent.principal().kind() == ToolPrincipalKind::Builtin
                    && intent.principal().id() == codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1
                    && intent.normalized_operation() == MANAGED_MUTATION_OPERATION_NAME_V1
            }) else {
                continue;
            };
            let applied = call.effects().iter().any(|effect| {
                effect.phase()
                    == codepursuit_core::ToolEffectPhase::OutcomeRecorded(EffectOutcome::Applied)
            });
            if !applied {
                continue;
            }
            if intent.resources().is_empty() {
                return Err(RuntimePortError::new(
                    "Applied managed edit is missing its canonical workspace path resources",
                ));
            }
            // integration_request verified the parent target and its source metadata
            // before publication. Only the first resource names a changed path.
            let integration =
                call.proposal().name() == crate::coding_child::CODING_INTEGRATE_OPERATION;
            for (index, resource) in intent.resources().iter().enumerate() {
                if integration && index > 0 {
                    if resource.starts_with("coding-task:")
                        || resource.starts_with("coding-source:")
                        || resource.starts_with("coding-base:")
                        || resource.starts_with("coding-merged:")
                    {
                        continue;
                    }
                    return Err(RuntimePortError::new(
                        "Applied coding integration has an unexpected resource after its target",
                    ));
                }
                let (workspace_id, path, access) = crate::tools::parse_workspace_resource(resource)
                    .ok_or_else(|| {
                        RuntimePortError::new(
                            "Applied managed edit has a noncanonical workspace path resource",
                        )
                    })?;
                if workspace_id != self.workspace.binding().workspace_id().as_str() {
                    continue;
                }
                if !matches!(
                    access,
                    "managed-write"
                        | "managed-delete"
                        | "managed-move-source"
                        | "managed-move-destination"
                ) {
                    return Err(RuntimePortError::new(
                        "Applied managed edit has an unsupported workspace access marker",
                    ));
                }
                edited = true;
                let path = WorkspaceRelativePathV1::new(path.to_owned()).map_err(|error| {
                    RuntimePortError::new(format!(
                        "Applied managed edit path resource is invalid: {error}"
                    ))
                })?;
                changed_paths.insert(path);
            }
        }
        if !edited {
            return Ok(Vec::new());
        }
        let changed_paths = Some(changed_paths.into_iter().collect());
        self.checks
            .iter()
            .map(|check| {
                let identity = serde_json::to_vec(&(
                    session_id.as_str(),
                    turn_id.as_str(),
                    attempt.id().as_str(),
                    check.id(),
                ))
                .expect("Hook identity is serializable");
                let digest = format!("{:x}", Sha256::digest(identity));
                check
                    .plan(
                        &self.workspace,
                        WorkspaceTrust::Trusted,
                        ToolCallId::new(format!("hook-{digest}")).expect("fixed-size Hook ID"),
                        EffectId::new(format!("hook-effect-{digest}"))
                            .expect("fixed-size effect ID"),
                        session_id,
                        turn_id,
                        attempt.id(),
                        changed_paths.clone(),
                    )
                    .map_err(|error| RuntimePortError::new(error.to_string()))
            })
            .collect()
    }

    pub(crate) fn authorizes(&self, intent: &ToolIntent) -> bool {
        self.checks
            .iter()
            .any(|check| check.authorizes(&self.workspace, intent))
    }

    pub(crate) fn latest_batch_has_configured_check(&self, turn: &TurnState) -> bool {
        turn.attempts().last().is_some_and(|attempt| {
            attempt.tool_calls().iter().any(|call| {
                call.intent()
                    .is_some_and(|intent| self.is_configured_check(intent))
            })
        })
    }

    pub(crate) fn feedback_limit_reached(&self, turn: &TurnState) -> bool {
        if self.checks.is_empty() {
            return false;
        }
        let mut consecutive_failures = 0;
        for attempt in turn.attempts().iter().rev() {
            let outcomes = attempt
                .tool_calls()
                .iter()
                .filter_map(|call| self.configured_outcome(call))
                .collect::<Vec<_>>();
            if outcomes.len() != self.checks.len() {
                continue;
            }
            if outcomes.iter().any(|outcome| {
                matches!(
                    outcome,
                    EffectOutcome::Cancelled | EffectOutcome::OutcomeUnknown
                )
            }) {
                continue;
            }
            if outcomes
                .iter()
                .any(|outcome| matches!(outcome, EffectOutcome::Failed | EffectOutcome::TimedOut))
            {
                consecutive_failures += 1;
                if consecutive_failures >= AFTER_EDIT_FEEDBACK_FAILURE_LIMIT {
                    return true;
                }
            } else if outcomes
                .iter()
                .all(|outcome| *outcome == EffectOutcome::Applied)
            {
                return false;
            }
        }
        consecutive_failures >= AFTER_EDIT_FEEDBACK_FAILURE_LIMIT
    }

    fn configured_outcome(&self, call: &ToolCallState) -> Option<EffectOutcome> {
        let intent = call.intent()?;
        if !self.is_configured_check(intent) {
            return None;
        }
        match call.committed_outcome()? {
            CanonicalToolOutcome::Effect(effect) => Some(effect.outcome),
            CanonicalToolOutcome::Effects(effects) if effects.effects().len() == 1 => {
                match effects.effects().first()? {
                    EffectDisposition::Observed(effect) => Some(effect.outcome),
                    EffectDisposition::NotExecuted(_) => None,
                }
            }
            CanonicalToolOutcome::Effects(_) | CanonicalToolOutcome::NotExecuted(_) => None,
        }
    }

    fn is_configured_check(&self, intent: &ToolIntent) -> bool {
        intent.principal().kind() == ToolPrincipalKind::Hook
            && self.checks.iter().any(|check| {
                check.id() == intent.principal().id() && check.authorizes(&self.workspace, intent)
            })
    }

    pub(crate) fn execute(
        &self,
        intent: &ToolIntent,
        cancellation: ProcessCancellation,
        output: Arc<dyn Fn(ProcessOutputChunk) + Send + Sync>,
    ) -> Result<codepursuit_core::ToolHandlerReturn, RuntimePortError> {
        let check = self
            .checks
            .iter()
            .find(|check| check.id() == intent.principal().id())
            .ok_or_else(|| RuntimePortError::new("Configured check is not loaded"))?;
        HookEffectExecutor::new(
            &self.workspace,
            check,
            WorkspaceTrust::Trusted,
            cancellation,
            output,
        )
        .execute_intent(intent)
        .map_err(|error| RuntimePortError::new(error.to_string()))
    }

    pub(crate) fn status(&self) -> Vec<String> {
        let mut lines = vec![
            "After-edit checks · Session config (after_edit) · once per edited batch".to_owned(),
            "Strong sandbox required · read-only Workspace · no network · cwd relative to Workspace root".to_owned(),
        ];
        for check in &self.checks {
            let id = check.id().escape_debug();
            let cwd = check.cwd().map_or(".", WorkspaceRelativePathV1::as_str);
            let timeout = check.timeout().as_millis();
            lines.push(format!("{id}: cwd {cwd:?} · timeout {timeout} ms"));
            lines.push(format!("  argv {:?}", check.command()));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_protocol::WorkspaceId;

    #[test]
    fn status_distinguishes_hook_scopes_and_argument_boundaries() {
        let root = tempfile::tempdir().unwrap();
        let workspace =
            ManagedWorkspace::open(root.path(), WorkspaceId::new("hook-status").unwrap()).unwrap();
        let one = AfterEditConfig {
            id: "lint".into(),
            command: vec!["python3".into(), "a b".into(), String::new()],
            cwd: Some("first/checks".into()),
            timeout_ms: 1537,
        };
        let two = AfterEditConfig {
            id: "other".into(),
            command: vec!["python3".into(), "a".into(), "b".into(), String::new()],
            cwd: Some("second/checks".into()),
            timeout_ms: 7001,
        };
        let at_root = AfterEditConfig {
            id: "root\ncheck".into(),
            command: vec!["python3".into(), "line\nbreak".into(), "x\ty".into()],
            cwd: None,
            timeout_ms: 30000,
        };
        let registry = HookRegistry::new(
            Arc::new(workspace),
            [one, two, at_root]
                .iter()
                .map(|check| check.build().unwrap())
                .collect(),
        );
        let lines = registry.status();
        assert!(lines[0].contains("Session config (after_edit)"));
        assert!(lines[1].contains("Strong sandbox required"));
        assert!(lines[1].contains("read-only Workspace"));
        assert!(lines[1].contains("no network"));
        assert_eq!(lines[2], r#"lint: cwd "first/checks" · timeout 1537 ms"#);
        assert_eq!(lines[3], r#"  argv ["python3", "a b", ""]"#);
        assert_eq!(lines[4], r#"other: cwd "second/checks" · timeout 7001 ms"#);
        assert_eq!(lines[5], r#"  argv ["python3", "a", "b", ""]"#);
        assert_eq!(lines[6], r#"root\ncheck: cwd "." · timeout 30000 ms"#);
        assert_eq!(lines[7], r#"  argv ["python3", "line\nbreak", "x\ty"]"#);
    }
}
