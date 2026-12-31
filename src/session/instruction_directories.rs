use super::{is_builtin_managed_edit_intent, parent_directory, workspace_read_path};
use crate::tools::{WORKSPACE_LIST_OPERATION, parse_workspace_resource};
use codepursuit_core::{
    IntentDigest, SemanticLedgerEntry, ToolIntent, WorkspaceInstructionScope,
    WorkspaceRelativePathV1,
};
use codepursuit_protocol::{
    CanonicalToolOutcome, EffectOutcome, ModelAttemptId, ToolCallId, ToolNotExecutedReason, TurnId,
    WorkspaceId,
};
use std::collections::{BTreeSet, HashMap};

pub(super) fn read_scope(
    intent: &ToolIntent,
    primary: &WorkspaceId,
) -> Option<WorkspaceInstructionScope> {
    let directory = if intent.normalized_operation() == WORKSPACE_LIST_OPERATION {
        let (workspace, path, _) = parse_workspace_resource(intent.resources().first()?)?;
        if workspace != primary.as_str() {
            return None;
        }
        (path != ".")
            .then(|| WorkspaceRelativePathV1::new(path).expect("canonical workspace.list path"))
    } else {
        parent_directory(&workspace_read_path(intent, primary)?)
    };
    Some(directory.map_or(
        WorkspaceInstructionScope::Root,
        WorkspaceInstructionScope::Directory,
    ))
}

fn instruction_directories(
    intent: &ToolIntent,
    primary: &WorkspaceId,
) -> Vec<WorkspaceRelativePathV1> {
    if is_builtin_managed_edit_intent(intent) {
        return edit_directories(intent, primary);
    }
    match read_scope(intent, primary) {
        Some(WorkspaceInstructionScope::Directory(path)) => vec![path],
        _ => Vec::new(),
    }
}

fn edit_directories(intent: &ToolIntent, primary: &WorkspaceId) -> Vec<WorkspaceRelativePathV1> {
    intent
        .resources()
        .iter()
        .filter_map(|resource| parse_workspace_resource(resource))
        .filter(|(workspace, _, access)| {
            workspace == primary.as_str()
                && matches!(
                    *access,
                    "managed-write"
                        | "managed-delete"
                        | "managed-move-source"
                        | "managed-move-destination"
                )
        })
        .filter_map(|(_, path, _)| {
            parent_directory(
                &WorkspaceRelativePathV1::new(path).expect("canonical managed edit path"),
            )
        })
        .collect()
}

type PendingDirectories =
    HashMap<(TurnId, ModelAttemptId, ToolCallId), (IntentDigest, Vec<WorkspaceRelativePathV1>)>;

#[derive(Default)]
pub(super) struct InstructionDirectories {
    cursor: usize,
    pending: PendingDirectories,
    directories: BTreeSet<WorkspaceRelativePathV1>,
    #[cfg(test)]
    inspected_entries: usize,
}

impl InstructionDirectories {
    #[cfg(test)]
    pub(super) fn pending_read_count(&self) -> usize {
        self.pending.len()
    }

    pub(super) fn refresh(
        &mut self,
        ledger: &[SemanticLedgerEntry],
        primary_workspace_id: &WorkspaceId,
    ) -> &BTreeSet<WorkspaceRelativePathV1> {
        // The journal only appends committed entries. A replacement Session
        // constructs a new fold from its own effective ledger.
        let suffix = &ledger[self.cursor..];
        #[cfg(test)]
        {
            self.inspected_entries += suffix.len();
        }
        for entry in suffix {
            match entry {
                SemanticLedgerEntry::CanonicalToolIntentRecorded {
                    turn_id,
                    attempt_id,
                    tool_call_id,
                    intent,
                    ..
                } => {
                    let directories = instruction_directories(intent, primary_workspace_id);
                    if !directories.is_empty() {
                        self.pending.insert(
                            (turn_id.clone(), attempt_id.clone(), tool_call_id.clone()),
                            (intent.digest().clone(), directories),
                        );
                    }
                }
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                    turn_id,
                    attempt_id,
                    tool_call_id,
                    intent_digest,
                    outcome,
                } => {
                    let key = (turn_id.clone(), attempt_id.clone(), tool_call_id.clone());
                    if let Some((recorded_digest, directories)) = self.pending.remove(&key)
                        && &recorded_digest == intent_digest
                        && match outcome {
                            CanonicalToolOutcome::Effect(effect) => {
                                effect.outcome == EffectOutcome::Applied
                            }
                            // A planned edit can return for reconsideration before any mutation.
                            CanonicalToolOutcome::NotExecuted(result) => matches!(
                                result.reason,
                                ToolNotExecutedReason::ProposalRejected { .. }
                            ),
                            _ => false,
                        }
                    {
                        self.directories.extend(directories);
                    }
                }
                _ => {}
            }
        }
        self.cursor = ledger.len();
        &self.directories
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{WORKSPACE_READ_OPERATION, workspace_resource};
    use codepursuit_core::{
        BUILTIN_TOOL_PRINCIPAL_ID_V1, EffectRecovery, PlannedEffect, ToolIntent, ToolPrincipal,
        ToolPrincipalKind, ToolProposal,
    };
    use codepursuit_protocol::{
        EffectId, EffectToolOutcome, NotExecutedToolOutcome, ToolNotExecutedReason, ToolResult,
        ToolResultInjectionBoundary, ToolResultSensitivity,
    };

    fn read_intent(
        turn: &str,
        attempt: &str,
        call: &str,
        selected_workspace: &str,
        path: &str,
    ) -> SemanticLedgerEntry {
        let tool_call_id = ToolCallId::new(call).unwrap();
        let arguments = serde_json::json!({
            "schema_version": 1,
            "path": path,
            "workspace_id": selected_workspace,
        })
        .to_string();
        let intent = ToolIntent::new(
            tool_call_id.clone(),
            ToolPrincipal::new(
                ToolPrincipalKind::Builtin,
                BUILTIN_TOOL_PRINCIPAL_ID_V1,
                WorkspaceId::new("primary").unwrap(),
            )
            .unwrap(),
            WORKSPACE_READ_OPERATION,
            &arguments,
            vec![workspace_resource(
                &WorkspaceId::new(selected_workspace).unwrap(),
                path,
                "read",
            )],
            Vec::new(),
            vec![PlannedEffect::new(
                EffectId::new("read-effect").unwrap(),
                EffectRecovery::SafeRetry,
            )],
        )
        .unwrap();
        SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: TurnId::new(turn).unwrap(),
            attempt_id: ModelAttemptId::new(attempt).unwrap(),
            tool_call_id: tool_call_id.clone(),
            proposal: ToolProposal::new(tool_call_id, WORKSPACE_READ_OPERATION, arguments).unwrap(),
            intent,
        }
    }

    fn outcome_for(
        intent_entry: &SemanticLedgerEntry,
        outcome: CanonicalToolOutcome,
    ) -> SemanticLedgerEntry {
        let SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id,
            attempt_id,
            tool_call_id,
            intent,
            ..
        } = intent_entry
        else {
            panic!("fixture must contain an intent");
        };
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            intent_digest: intent.digest().clone(),
            outcome,
        }
    }

    fn effect(outcome: EffectOutcome) -> CanonicalToolOutcome {
        CanonicalToolOutcome::Effect(EffectToolOutcome {
            effect_id: EffectId::new("read-effect").unwrap(),
            outcome,
            result: Some(
                ToolResult::json(
                    "{}",
                    ToolResultSensitivity::Workspace,
                    ToolResultInjectionBoundary::ToolOutput,
                )
                .unwrap(),
            ),
        })
    }

    fn directory(path: &str) -> WorkspaceRelativePathV1 {
        WorkspaceRelativePathV1::new(path.to_owned()).unwrap()
    }

    #[test]
    fn refresh_folds_only_new_entries_and_matches_intent_across_refreshes() {
        let primary = WorkspaceId::new("primary").unwrap();
        let intent = read_intent("turn", "attempt", "call", "primary", "src/note.txt");
        let mut ledger = vec![intent.clone()];
        let mut cache = InstructionDirectories::default();

        assert!(cache.refresh(&ledger, &primary).is_empty());
        assert_eq!(cache.cursor, 1);
        assert_eq!(cache.inspected_entries, 1);
        assert_eq!(cache.pending.len(), 1);
        assert!(cache.refresh(&ledger, &primary).is_empty());
        assert_eq!(cache.inspected_entries, 1);

        ledger.push(outcome_for(&intent, effect(EffectOutcome::Applied)));
        assert_eq!(
            cache.refresh(&ledger, &primary),
            &BTreeSet::from([directory("src")])
        );
        assert_eq!(cache.cursor, 2);
        assert_eq!(cache.inspected_entries, 2);
        assert!(cache.pending.is_empty());
        assert_eq!(
            cache.refresh(&ledger, &primary),
            &BTreeSet::from([directory("src")])
        );
        assert_eq!(cache.inspected_entries, 2);
        assert_eq!(
            cache.directories,
            super::super::successful_workspace_read_directories(&ledger, &primary)
        );
    }

    #[test]
    fn fold_uses_full_identity_digest_and_primary_root() {
        let primary = WorkspaceId::new("primary").unwrap();
        let intents = [
            read_intent("turn-1", "attempt-1", "call-1", "primary", "one/file"),
            read_intent("turn-2", "attempt-1", "call-1", "primary", "two/file"),
            read_intent("turn-1", "attempt-2", "call-1", "primary", "three/file"),
            read_intent("turn-1", "attempt-1", "call-2", "primary", "four/file"),
            read_intent("turn-1", "attempt-1", "root", "primary", "root.txt"),
            read_intent("turn-1", "attempt-1", "linked", "linked", "linked/file"),
            read_intent("turn-1", "attempt-1", "mismatch", "primary", "wrong/file"),
        ];
        let mut ledger = intents.to_vec();
        for intent in intents.iter().take(6).rev() {
            ledger.push(outcome_for(intent, effect(EffectOutcome::Applied)));
        }
        let mut mismatched = outcome_for(&intents[6], effect(EffectOutcome::Applied));
        if let SemanticLedgerEntry::CanonicalToolOutcomeCommitted { intent_digest, .. } =
            &mut mismatched
        {
            *intent_digest = IntentDigest::new("different-digest").unwrap();
        }
        ledger.push(mismatched);

        let mut cache = InstructionDirectories::default();
        assert_eq!(
            cache.refresh(&ledger, &primary),
            &BTreeSet::from([
                directory("one"),
                directory("two"),
                directory("three"),
                directory("four"),
            ])
        );
        assert!(cache.pending.is_empty());
    }

    #[test]
    fn committed_unsuccessful_outcomes_remove_pending_reads() {
        let primary = WorkspaceId::new("primary").unwrap();
        let outcomes = [
            effect(EffectOutcome::Failed),
            effect(EffectOutcome::Cancelled),
            effect(EffectOutcome::TimedOut),
            effect(EffectOutcome::OutcomeUnknown),
            CanonicalToolOutcome::NotExecuted(NotExecutedToolOutcome {
                reason: ToolNotExecutedReason::ApprovalDenied,
            }),
        ];
        let intents: Vec<_> = (0..outcomes.len())
            .map(|index| {
                read_intent(
                    "turn",
                    "attempt",
                    &format!("call-{index}"),
                    "primary",
                    &format!("dir-{index}/file"),
                )
            })
            .collect();
        let mut ledger = intents.clone();
        let mut cache = InstructionDirectories::default();
        assert!(cache.refresh(&ledger, &primary).is_empty());
        assert_eq!(cache.pending.len(), intents.len());
        ledger.extend(
            intents
                .iter()
                .zip(outcomes)
                .map(|(intent, outcome)| outcome_for(intent, outcome)),
        );
        assert!(cache.refresh(&ledger, &primary).is_empty());
        assert!(cache.pending.is_empty());
    }
}
