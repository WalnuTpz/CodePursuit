use super::*;
use sha2::{Digest, Sha256};

impl RewindPlan {
    /// Read the progress of the same rewind across separate invocations.
    pub fn for_session(
        database_path: &Path,
        parent: &SqliteRuntimeJournal,
        checkpoint_id: &CheckpointId,
        cas_root: &Path,
        workspaces: &[&ManagedWorkspace],
    ) -> Result<Self, RewindError> {
        let child_id = rewind_child_id(parent, checkpoint_id);
        preview_for_child(
            database_path,
            parent,
            checkpoint_id,
            child_id,
            cas_root,
            workspaces,
        )
    }

    pub fn preview_id(&self) -> &str {
        &self.preview_id
    }

    pub fn child_session_id(&self) -> &SessionId {
        &self.child_session_id
    }

    pub fn existing_child_session_id(&self) -> Option<&SessionId> {
        self.child_revision.map(|_| &self.child_session_id)
    }

    pub fn completed_paths(&self) -> Vec<RewindPath> {
        path_values(&self.completed_paths)
    }

    pub fn existing_outcome(&self) -> Option<RewindOutcome> {
        self.child_state.map(|state| {
            rewind_outcome(
                self.child_session_id.clone(),
                state,
                self,
                &self.completed_paths,
            )
        })
    }
}

pub(super) fn rewind_child_id(
    parent: &SqliteRuntimeJournal,
    checkpoint_id: &CheckpointId,
) -> SessionId {
    SessionId::new(format!(
        "{}:rewind:{}:r{}",
        parent.projection().session_id().as_str(),
        checkpoint_id.as_str(),
        parent.projection().revision().0
    ))
    .expect("a derived rewind Session ID is non-empty")
}

pub(super) fn preview_for_child(
    database_path: &Path,
    parent: &SqliteRuntimeJournal,
    checkpoint_id: &CheckpointId,
    child_session_id: SessionId,
    cas_root: &Path,
    workspaces: &[&ManagedWorkspace],
) -> Result<RewindPlan, RewindError> {
    // Check just the target row before opening an existing recovery journal.
    let child = match SqliteRuntimeJournal::read_session_descriptor(
        database_path,
        child_session_id.clone(),
    ) {
        Ok(_) => Some(SqliteRuntimeJournal::open_read_only(
            database_path,
            child_session_id.clone(),
        )?),
        Err(SqliteJournalError::SessionNotFound { .. }) => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(child) = &child {
        if !child.lineage().is_some_and(|lineage| {
            lineage.parent_session_id() == parent.projection().session_id()
                && lineage.parent_checkpoint_id() == checkpoint_id
        }) {
            return Err(RewindError::InvalidBranchState);
        }
        for workspace in workspaces {
            child.verify_workspace_root_binding(workspace.binding())?;
        }
        if let Some(turn) = child.projection().current_turn()
            && (turn.id() != &rewind_named_id(child_session_id.as_str(), "turn", TurnId::new)
                || turn
                    .attempts()
                    .iter()
                    .any(|attempt| attempt.id() != &rewind_attempt_id(&child_session_id)))
        {
            return Err(RewindError::InvalidBranchState);
        }
    }
    build_plan(
        parent,
        checkpoint_id,
        cas_root,
        workspaces,
        child_session_id,
        child.as_ref(),
    )
}

pub(super) fn terminal_state(child: &SqliteRuntimeJournal, settled: bool) -> Option<RewindState> {
    let projection = child.projection();
    let terminal = projection.current_turn()?.terminal()?;
    let has_status = |status| {
        projection
            .managed_mutations()
            .iter()
            .any(|record| projection.managed_mutation_status(record.mutation_id()) == Some(status))
    };
    if has_status(ManagedMutationStatus::RecoveryRequired) {
        return Some(RewindState::RecoveryRequired);
    }
    if has_status(ManagedMutationStatus::Conflict) {
        return Some(RewindState::Conflict);
    }
    Some(
        if settled
            && terminal == codepursuit_core::TurnTerminalState::Interrupted
            && projection
                .current_attempt()
                .and_then(|attempt| attempt.outcome())
                == Some(codepursuit_core::ModelAttemptOutcome::Completed)
        {
            RewindState::Completed
        } else {
            RewindState::RecoveryRequired
        },
    )
}

pub(super) fn inspect_pending(
    child: Option<&SqliteRuntimeJournal>,
    workspaces: &BTreeMap<String, &ManagedWorkspace>,
    blockers: &mut Vec<RewindBlocker>,
    reviewed_stages: &mut HashMap<WorkspaceMutationId, codepursuit_core::PlatformFileIdentityV1>,
) -> Result<Vec<ExpectedWorkspaceBaseV1>, RewindError> {
    let mut observed = Vec::new();
    let Some(child) = child else {
        return Ok(observed);
    };
    for record in child.projection().managed_mutations() {
        if !matches!(
            child.managed_mutation_status(record.mutation_id()),
            Some(ManagedMutationStatus::Prepared | ManagedMutationStatus::Applied)
        ) {
            continue;
        }
        let workspace = workspaces
            .get(record.workspace_id().as_str())
            .ok_or(RewindError::InvalidBranchState)?;
        let target = workspace.inspect_expected_base(record.relative_target())?;
        if matches!(target, ExpectedWorkspaceBaseV1::Absent)
            && record.operation() == ManagedMutationOperation::Create
            && child.managed_mutation_status(record.mutation_id())
                == Some(ManagedMutationStatus::Prepared)
            && matches!(
                crate::managed_effect_phase(child, record),
                Ok(codepursuit_core::ToolEffectPhase::Started)
            )
        {
            // A published create leaves no displaced file. Without the original
            // stage we cannot distinguish an interrupted write from a later deletion.
            let name = workspace.auxiliary_entry_name(record);
            let stage = record
                .relative_target()
                .as_str()
                .rsplit_once('/')
                .map_or_else(|| name.clone(), |(parent, _)| format!("{parent}/{name}"));
            let stage =
                WorkspaceRelativePathV1::new(stage).map_err(|_| RewindError::InvalidBranchState)?;
            let staged = workspace.inspect_expected_base(&stage)?;
            if let ExpectedWorkspaceBaseV1::Existing { identity, .. } = &staged
                && matches_content(&staged, record.proposed())
            {
                reviewed_stages.insert(record.mutation_id().clone(), identity.clone());
            } else {
                blockers.push(RewindBlocker::UncertainCreation {
                    workspace_id: record.workspace_id().clone(),
                    path: record.relative_target().as_str().to_owned(),
                });
            }
            observed.push(staged);
        }
        observed.push(target);
        if let Some(destination) = record.move_destination() {
            observed.push(workspace.inspect_expected_base(destination)?);
        }
    }
    Ok(observed)
}

// Bind the reviewed scope to its immutable parent records, root identities,
// and progress. The mutation records bind the file digests without rereading the files.
pub(super) fn preview_id(
    parent: &SqliteRuntimeJournal,
    checkpoint: &Checkpoint,
    suffix: &[ManagedMutationRecordV1],
    child: Option<&SqliteRuntimeJournal>,
    (steps, pending): (&[PlannedInverse], &[ExpectedWorkspaceBaseV1]),
    blockers: &[RewindBlocker],
    limitations: &[RewindLimitation],
) -> String {
    let mut hash = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    };
    field(b"codepursuit-rewind-preview-v1");
    field(parent.projection().session_id().as_str().as_bytes());
    field(&parent.projection().revision().0.to_be_bytes());
    field(checkpoint.checkpoint_id().as_str().as_bytes());
    field(&checkpoint.revision().0.to_be_bytes());
    field(&checkpoint.ledger_entry_count().to_be_bytes());
    field(&(checkpoint.workspaces().len() as u64).to_be_bytes());
    for binding in checkpoint.workspaces() {
        field(binding.workspace_id().as_str().as_bytes());
        field(binding.root_identity().as_bytes());
    }
    field(&(suffix.len() as u64).to_be_bytes());
    for record in suffix {
        field(record.canonical_intent_arguments().as_bytes());
    }
    if let Some(child) = child {
        field(child.projection().session_id().as_str().as_bytes());
        field(&child.projection().revision().0.to_be_bytes());
        field(&(child.projection().managed_mutations().len() as u64).to_be_bytes());
        for record in child.projection().managed_mutations() {
            field(record.canonical_intent_arguments().as_bytes());
        }
    } else {
        field(b"");
    }
    field(&(steps.len() as u64).to_be_bytes());
    for step in steps {
        field(&(step.index as u64).to_be_bytes());
        if let Some(ExpectedWorkspaceBaseV1::Existing { identity, .. }) = &step.expected_base {
            field(identity.as_bytes());
        } else {
            field(b"");
        }
    }
    field(&(pending.len() as u64).to_be_bytes());
    for observed in pending {
        match observed {
            ExpectedWorkspaceBaseV1::Absent => field(b""),
            ExpectedWorkspaceBaseV1::Existing { identity, content } => {
                field(identity.as_bytes());
                field(content.digest().to_lower_hex().as_bytes());
            }
        }
    }
    field(&serde_json::to_vec(&(blockers, limitations)).expect("rewind details are serializable"));
    format!("{:x}", hash.finalize())
}
