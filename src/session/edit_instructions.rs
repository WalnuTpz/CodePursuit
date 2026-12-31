use super::{
    ManagedWorkspace, SessionRuntime, SessionRuntimeError, WorkspaceInstructionPolicy,
    parent_directory, rejected_workspace_instructions, rule_instructions,
};
use codepursuit_core::{
    ContextFragment, ContextFragmentContent, ContextFragmentSource, ContextInstruction,
    ManagedMutationRecordV1, ReducerAction, ReducerCommand, ReducerEvent, RequestRuleDigest,
    RuntimeDriverError, RuntimeIds, SemanticLedgerEntry, WorkspaceInstructionScope,
    WorkspaceRelativePathV1, reduce,
};
use codepursuit_protocol::ModelAttemptId;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;

pub(super) fn rule_digest(fragment: &ContextFragment) -> Option<RequestRuleDigest> {
    let directory = match fragment.source() {
        ContextFragmentSource::PersonalInstruction { label } if label == "AGENTS.md" => None,
        ContextFragmentSource::ProjectInstruction { path, scope } if is_project_rule(path) => {
            match scope {
                WorkspaceInstructionScope::Root => None,
                WorkspaceInstructionScope::Directory(directory) => Some(directory.clone()),
            }
        }
        _ => return None,
    };
    let ContextFragmentContent::Text(text) = fragment.content() else {
        unreachable!("instruction fragments are text")
    };
    // The rendered text includes the source and scope as well as the body.
    Some(RequestRuleDigest {
        directory,
        digest: Sha256::digest(text.as_bytes()).into(),
    })
}

fn is_project_rule(path: &WorkspaceRelativePathV1) -> bool {
    matches!(
        path.as_str().rsplit('/').next(),
        Some("AGENTS.md" | "CLAUDE.md")
    )
}

pub(super) struct RequestRules {
    attempt: ModelAttemptId,
    rules: Arc<[RequestRuleDigest]>,
}

impl RequestRules {
    pub(super) fn for_attempt(&self, attempt: &ModelAttemptId) -> Option<Arc<[RequestRuleDigest]>> {
        (&self.attempt == attempt).then(|| Arc::clone(&self.rules))
    }
}

impl SessionRuntime {
    pub(super) fn request_rules(&self) -> Option<RequestRules> {
        if self.instruction_policy == WorkspaceInstructionPolicy::Disabled {
            return None;
        }
        let request = self.last_context.as_ref()?;
        Some(RequestRules {
            attempt: request.attempt_id.clone(),
            rules: Arc::clone(&request.rules),
        })
    }

    pub(super) fn discover_personal_root(&mut self) -> Result<(), SessionRuntimeError> {
        if self.instruction_policy != WorkspaceInstructionPolicy::Disabled
            && self.personal_workspace.is_none()
            && let Some(root) = self.personal_root_path.as_ref()
        {
            match ManagedWorkspace::open(root, self.workspace.binding().workspace_id().clone()) {
                Ok(workspace) => self.personal_workspace = Some(Arc::new(workspace)),
                Err(error) if crate::product::workspace_error_is_not_found(&error) => {}
                Err(error) => return Err(rejected_workspace_instructions(error.to_string())),
            }
        }
        Ok(())
    }

    fn edit_rules_match(
        &mut self,
        record: &ManagedMutationRecordV1,
    ) -> Result<bool, SessionRuntimeError> {
        self.discover_personal_root()?;
        let directories = std::iter::once(record.relative_target())
            .chain(record.move_destination())
            .filter_map(parent_directory)
            .collect();
        let current = rule_instructions(
            &self.workspace,
            self.personal_workspace.as_deref(),
            self.instruction_policy,
            &self.instruction_exclusions,
            &directories,
        )?;
        let Some(seen) = self
            .projection()
            .current_attempt()
            .and_then(|attempt| attempt.request_rules())
        else {
            return Ok(false);
        };
        let applicable = seen.iter().filter(|rule| {
            rule.directory.as_ref().is_none_or(|scope| {
                directories
                    .iter()
                    .any(|directory| Path::new(directory.as_str()).starts_with(scope.as_str()))
            })
        });
        let current = ContextInstruction::ordered_fragments(&current)
            .filter_map(|fragment| rule_digest(&fragment));
        Ok(current.eq(applicable.cloned()))
    }

    pub(super) fn reconsider_edit(
        &mut self,
        record: &ManagedMutationRecordV1,
    ) -> Result<bool, SessionRuntimeError> {
        if self.instruction_policy == WorkspaceInstructionPolicy::Disabled
            || self.workspace.binding().workspace_id() != record.workspace_id()
        {
            return Ok(false);
        }
        let checked = self.edit_rules_match(record);
        if matches!(checked, Ok(true)) {
            return Ok(false);
        }

        // Settle even an unreadable rule's edit. Reopening after repair then
        // discovers its directory before the first request.
        let binding = record.tool_intent();
        let expected_revision = self.projection().revision();
        let reduction = reduce(
            self.projection(),
            ReducerCommand {
                expected_revision,
                action: ReducerAction::RejectStaleManagedEdit {
                    attempt_id: binding.attempt_id().clone(),
                    tool_call_id: binding.tool_call_id().clone(),
                    intent_digest: binding.intent_digest().clone(),
                },
            },
        )
        .map_err(RuntimeDriverError::from)?;
        let [ReducerEvent::ToolOutcomeCommitted { outcome, .. }] = reduction.events() else {
            unreachable!("a stale edit produces one unexecuted tool outcome")
        };
        let entry = SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id: binding.turn_id().clone(),
            attempt_id: binding.attempt_id().clone(),
            tool_call_id: binding.tool_call_id().clone(),
            intent_digest: binding.intent_digest().clone(),
            outcome: outcome.clone(),
        };
        self.journal.commit(
            self.ids.next_command_id()?,
            expected_revision,
            reduction,
            vec![entry],
        )?;
        if let Err(error) = checked {
            self.driver
                .fail_active_turn(&mut self.journal, &mut self.ids)?;
            return Err(error);
        }
        self.refresh_edit_rules()?;
        Ok(true)
    }

    pub(super) fn refresh_changed_rule(
        &mut self,
        record: &ManagedMutationRecordV1,
    ) -> Result<(), SessionRuntimeError> {
        if matches!(
            self.instruction_policy,
            WorkspaceInstructionPolicy::Agents | WorkspaceInstructionPolicy::AgentsAndClaude
        ) && self.workspace.binding().workspace_id() == record.workspace_id()
            && (is_project_rule(record.relative_target())
                || record.move_destination().is_some_and(is_project_rule))
        {
            self.refresh_edit_rules()?;
        }
        Ok(())
    }

    fn refresh_edit_rules(&mut self) -> Result<(), SessionRuntimeError> {
        let directories = self.successful_workspace_read_directories();
        match self.workspace_context_for_read_directories(&directories) {
            Ok(compiler) => self.install_workspace_context(self.skill_catalog.clone(), compiler),
            Err(error) => {
                self.driver
                    .fail_active_turn(&mut self.journal, &mut self.ids)?;
                return Err(error);
            }
        }
        Ok(())
    }
}
