use crate::{SessionRuntime, ToolView};
use codepursuit_core::{
    CasBlobReferenceV1, ManagedMutationConflictReason, ManagedMutationOperation,
    ManagedMutationRecoveryReason, ManagedMutationSettlement, ManagedMutationStatus,
};
use codepursuit_protocol::{ModelAttemptId, ToolCallId, TurnId, WorkspaceId};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct InspectionState {
    records: Vec<InspectionRecord>,
    selected: Option<ToolIdentity>,
    details: Arc<Vec<ManagedDetail>>,
    cache: Vec<CachedDiff>,
    approval_preview: Option<Arc<EditPreview>>,
}

impl InspectionState {
    pub(super) fn sync(&mut self, runtime: &SessionRuntime) {
        self.approval_preview = pending_edit_preview(runtime).map(Arc::new);
        self.sync_records(runtime);
        self.materialize(runtime);
    }

    fn sync_records(&mut self, runtime: &SessionRuntime) {
        self.records = runtime
            .projection()
            .managed_mutation_states()
            .map(|(record, status, settlement)| {
                let binding = record.tool_intent();
                InspectionRecord {
                    identity: DiffIdentity {
                        workspace_id: record.workspace_id().clone(),
                        tool: ToolIdentity {
                            turn_id: binding.turn_id().clone(),
                            attempt_id: binding.attempt_id().clone(),
                            tool_call_id: binding.tool_call_id().clone(),
                            intent_digest: binding.intent_digest().as_str().to_owned(),
                        },
                        operation: record.operation(),
                        path: record.relative_target().as_str().to_owned(),
                        move_destination: record
                            .move_destination()
                            .map(|path| path.as_str().to_owned()),
                        backup: record.backup().cloned(),
                        proposed: record.proposed().cloned(),
                    },
                    status,
                    settlement,
                }
            })
            .collect();
    }

    pub(super) fn select(&mut self, runtime: &SessionRuntime, tool: Option<&ToolView>) {
        self.selected = tool.map(ToolIdentity::from);
        self.materialize(runtime);
    }

    pub(super) fn details(&self) -> Arc<Vec<ManagedDetail>> {
        Arc::clone(&self.details)
    }

    pub(super) fn approval_preview(&self) -> Option<Arc<EditPreview>> {
        self.approval_preview.clone()
    }

    pub(super) fn managed_history_for_path(
        &mut self,
        runtime: &SessionRuntime,
        workspace_id: &WorkspaceId,
        path: &str,
    ) -> Vec<String> {
        self.sync_records(runtime);
        let records = self
            .records
            .iter()
            .filter(|record| {
                &record.identity.workspace_id == workspace_id
                    && (record.identity.path == path
                        || record.identity.move_destination.as_deref() == Some(path))
            })
            .cloned()
            .collect::<Vec<_>>();
        if records.is_empty() {
            return vec![format!(
                "No recorded managed mutation for Workspace {} path {path} in this Session.",
                workspace_id.as_str()
            )];
        }

        let total = records.len();
        let mut lines = vec![format!(
            "Session managed history · Workspace {} · durable backup/proposal; not the current Workspace",
            workspace_id.as_str()
        )];
        for (index, record) in records.into_iter().enumerate() {
            let diff = self.read_cached_diff(runtime, &record.identity);
            let mut details =
                mutation_lines(&record.identity, record.status, record.settlement, &diff);
            let operation = details.remove(0);
            lines.push(format!("Record {}/{} · {operation}", index + 1, total));
            lines.extend(details);
        }
        lines
    }

    fn read_cached_diff(
        &mut self,
        runtime: &SessionRuntime,
        identity: &DiffIdentity,
    ) -> Result<Vec<String>, String> {
        if let Some(index) = self
            .cache
            .iter()
            .position(|cached| &cached.identity == identity)
        {
            return self.cache[index].diff.clone();
        }
        let diff = read_diff(runtime, identity);
        self.cache.push(CachedDiff {
            identity: identity.clone(),
            diff: diff.clone(),
        });
        diff
    }

    fn materialize(&mut self, runtime: &SessionRuntime) {
        let Some(selected) = &self.selected else {
            self.details = Arc::default();
            return;
        };
        let Some(record) = self
            .records
            .iter()
            .find(|record| &record.identity.tool == selected)
            .cloned()
        else {
            self.details = Arc::default();
            return;
        };
        let diff = self.read_cached_diff(runtime, &record.identity);
        let lines = detail_lines(&record.identity, record.status, record.settlement, &diff);
        let tool = record.identity.tool;
        self.details = Arc::new(vec![ManagedDetail {
            turn_id: tool.turn_id,
            attempt_id: tool.attempt_id,
            tool_call_id: tool.tool_call_id,
            intent_digest: tool.intent_digest,
            lines,
        }]);
    }
}

pub(super) struct EditPreview {
    pub(super) tool_call_id: ToolCallId,
    pub(super) path: String,
    pub(super) integration_diff: Option<Vec<String>>,
    pub(super) move_destination: Option<String>,
    pub(super) new_text: String,
    pub(super) edits: Vec<EditPreviewReplacement>,
    pub(super) delete: bool,
}

pub(super) struct EditPreviewReplacement {
    pub(super) old_text: String,
    pub(super) new_text: String,
}

fn pending_edit_preview(runtime: &SessionRuntime) -> Option<EditPreview> {
    let tool = runtime
        .projection()
        .current_turn()?
        .attempts()
        .iter()
        .flat_map(|attempt| attempt.tool_calls())
        .find(|tool| {
            tool.approval()
                .is_some_and(|approval| approval.decision().is_none())
        })?;
    let proposal = tool.proposal();
    let integration_diff = crate::changes::pending_integration_diff(runtime, tool);
    if !matches!(
        proposal.name(),
        crate::WORKSPACE_WRITE_OPERATION
            | crate::WORKSPACE_PATCH_OPERATION
            | crate::WORKSPACE_DELETE_OPERATION
            | crate::WORKSPACE_MOVE_OPERATION
    ) && integration_diff.is_none()
    {
        return None;
    }
    let arguments: serde_json::Value = serde_json::from_str(proposal.finalized_arguments())
        .expect("a planned managed edit has valid JSON arguments");
    let text = |key: &str| {
        arguments[key]
            .as_str()
            .expect("the managed planner validated this edit field")
            .to_owned()
    };
    let is_patch = proposal.name() == crate::WORKSPACE_PATCH_OPERATION;
    let is_delete = proposal.name() == crate::WORKSPACE_DELETE_OPERATION;
    let is_move = proposal.name() == crate::WORKSPACE_MOVE_OPERATION;
    let edits = if is_patch {
        arguments["edits"]
            .as_array()
            .expect("the managed planner validated patch edits")
            .iter()
            .map(|edit| EditPreviewReplacement {
                old_text: edit["old_text"]
                    .as_str()
                    .expect("the managed planner validated patch old_text")
                    .to_owned(),
                new_text: edit["new_text"]
                    .as_str()
                    .expect("the managed planner validated patch new_text")
                    .to_owned(),
            })
            .collect()
    } else {
        Vec::new()
    };
    Some(EditPreview {
        tool_call_id: proposal.tool_call_id().clone(),
        path: if is_move {
            text("source")
        } else {
            text("path")
        },
        move_destination: is_move.then(|| text("destination")),
        new_text: if is_patch || is_delete || is_move || integration_diff.is_some() {
            String::new()
        } else {
            text("content")
        },
        integration_diff,
        edits,
        delete: is_delete,
    })
}

#[derive(Clone)]
struct InspectionRecord {
    identity: DiffIdentity,
    status: ManagedMutationStatus,
    settlement: Option<ManagedMutationSettlement>,
}

#[derive(Clone)]
pub(super) struct ManagedDetail {
    turn_id: TurnId,
    attempt_id: ModelAttemptId,
    tool_call_id: ToolCallId,
    intent_digest: String,
    pub(super) lines: Vec<String>,
}

impl ManagedDetail {
    pub(super) fn matches(&self, tool: &ToolView) -> bool {
        self.turn_id == tool.turn_id
            && self.attempt_id == tool.attempt_id
            && self.tool_call_id == tool.tool_call_id
            && self.intent_digest == tool.intent_digest
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ToolIdentity {
    turn_id: TurnId,
    attempt_id: ModelAttemptId,
    tool_call_id: ToolCallId,
    intent_digest: String,
}

impl From<&ToolView> for ToolIdentity {
    fn from(tool: &ToolView) -> Self {
        Self {
            turn_id: tool.turn_id.clone(),
            attempt_id: tool.attempt_id.clone(),
            tool_call_id: tool.tool_call_id.clone(),
            intent_digest: tool.intent_digest.clone(),
        }
    }
}

struct CachedDiff {
    identity: DiffIdentity,
    diff: Result<Vec<String>, String>,
}

#[derive(Clone, PartialEq, Eq)]
struct DiffIdentity {
    workspace_id: WorkspaceId,
    tool: ToolIdentity,
    operation: ManagedMutationOperation,
    path: String,
    move_destination: Option<String>,
    backup: Option<CasBlobReferenceV1>,
    proposed: Option<CasBlobReferenceV1>,
}

fn read_diff(runtime: &SessionRuntime, identity: &DiffIdentity) -> Result<Vec<String>, String> {
    crate::changes::managed_mutation_diff(
        identity.operation,
        &identity.path,
        identity.backup.as_ref(),
        identity.proposed.as_ref(),
        |reference| {
            runtime
                .read_managed_blob(reference)
                .map_err(|error| error.to_string())
        },
    )
}

fn detail_lines(
    identity: &DiffIdentity,
    status: ManagedMutationStatus,
    settlement: Option<ManagedMutationSettlement>,
    diff: &Result<Vec<String>, String>,
) -> Vec<String> {
    let mut lines = vec!["durable backup/proposal; not the current Workspace".to_owned()];
    lines.extend(mutation_lines(identity, status, settlement, diff));
    lines
}

fn mutation_lines(
    identity: &DiffIdentity,
    status: ManagedMutationStatus,
    settlement: Option<ManagedMutationSettlement>,
    diff: &Result<Vec<String>, String>,
) -> Vec<String> {
    let mut lines = vec![
        format!("Workspace ID  {}", identity.workspace_id.as_str()),
        match &identity.move_destination {
            Some(destination) => format!("move {} → {destination}", identity.path),
            None => format!("{} {}", identity.operation.as_str(), identity.path),
        },
        format!("status  {}", status_label(status)),
    ];
    if let Some(settlement) = settlement {
        lines.push(format!("settlement  {}", settlement_label(settlement)));
    }
    match diff {
        Ok(diff) => lines.extend(diff.iter().cloned()),
        Err(reason) => lines.push(format!("diff unavailable: {reason}")),
    }
    lines
}

fn status_label(status: ManagedMutationStatus) -> &'static str {
    match status {
        ManagedMutationStatus::Prepared => "prepared · not applied",
        ManagedMutationStatus::Applied => "applied · not finalized",
        ManagedMutationStatus::Finalized => "applied · finalized",
        ManagedMutationStatus::Conflict => "conflict · proposal not applied",
        ManagedMutationStatus::RecoveryRequired => "recovery required",
    }
}

fn settlement_label(settlement: ManagedMutationSettlement) -> &'static str {
    match settlement {
        ManagedMutationSettlement::Conflict(ManagedMutationConflictReason::ExpectedBaseChanged) => {
            "expected base changed"
        }
        ManagedMutationSettlement::RecoveryRequired(
            ManagedMutationRecoveryReason::AtomicPublicationOutcomeUnknown,
        ) => "atomic publication outcome unknown",
        ManagedMutationSettlement::RecoveryRequired(
            ManagedMutationRecoveryReason::DirectoryDurabilityUnknown,
        ) => "directory durability unknown",
        ManagedMutationSettlement::RecoveryRequired(
            ManagedMutationRecoveryReason::NamespaceChanged,
        ) => "namespace changed",
        ManagedMutationSettlement::RecoveryRequired(
            ManagedMutationRecoveryReason::FilesystemOutcomeUnknown,
        ) => "filesystem outcome unknown",
    }
}
