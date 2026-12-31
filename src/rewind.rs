mod review;

use crate::{ManagedWriteCommandIds, ManagedWriteOutcome, ManagedWriteRuntime};
use codepursuit_core::{
    ApprovalState, AuthorizationDecision, CasBlobReferenceV1, EffectRecovery,
    ExpectedWorkspaceBaseV1, JournalCommit, LOCAL_REWIND_PRINCIPAL_ID,
    MANAGED_MUTATION_OPERATION_NAME_V1, ManagedMutationOperation, ManagedMutationRecordV1,
    ManagedMutationStatus, PlannedEffect, ReducerAction, ReducerCommand, SemanticLedgerEntry,
    ToolIntent, ToolIntentBindingV1, ToolPrincipal, ToolPrincipalKind, ToolProposal, TurnLifecycle,
    WorkspaceRelativePathV1, reduce,
};
use codepursuit_platform::{ManagedWorkspace, WorkspaceFsError};
use codepursuit_protocol::{
    ApprovalDecision, ApprovalId, CanonicalToolOutcome, CheckpointId, CommandId, EffectDisposition,
    EffectId, EffectOutcome, ModelAttemptId, SessionId, ToolCallId, TurnId, WorkspaceId,
    WorkspaceMutationId,
};
use codepursuit_storage::{
    Checkpoint, MutationBlobInput, PrepareMutationRequest, SqliteJournalError, SqliteRuntimeJournal,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::fmt;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindCoverage {
    Full,
    ManagedOnly,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RewindBlocker {
    InterveningChange {
        workspace_id: WorkspaceId,
        path: String,
        previous_result: String,
        next_base: String,
        copy_before: Option<String>,
    },
    WorkspaceDrift {
        workspace_id: WorkspaceId,
        path: String,
    },
    UnsettledManagedMutation {
        workspace_id: WorkspaceId,
        path: String,
    },
    UncertainCreation {
        workspace_id: WorkspaceId,
        path: String,
    },
    MissingManagedContent {
        workspace_id: WorkspaceId,
        path: String,
    },
}

impl fmt::Display for RewindBlocker {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InterveningChange {
                workspace_id,
                path,
                previous_result,
                next_base,
                copy_before,
            } => {
                write!(
                    out,
                    "{}:{path} changed between managed edits ({previous_result} → {next_base}). If available, choose a later checkpoint with --to.",
                    workspace_id.as_str()
                )?;
                if let Some(id) = copy_before {
                    write!(
                        out,
                        " To keep the intervening version, add --copy-before {} to the standalone rewind preview and redirect output to a new file.",
                        id.as_str()
                    )?;
                }
                Ok(())
            }
            Self::WorkspaceDrift { workspace_id, path } => {
                write!(out, "workspace drift at {}:{path}", workspace_id.as_str())
            }
            Self::UnsettledManagedMutation { workspace_id, path } => {
                write!(
                    out,
                    "unsettled managed mutation at {}:{path}",
                    workspace_id.as_str()
                )
            }
            Self::UncertainCreation { workspace_id, path } => write!(
                out,
                "An interrupted write may have restored {}:{path} before it was removed. Check the child Session and keep the current files before recovering manually.",
                workspace_id.as_str()
            ),
            Self::MissingManagedContent { workspace_id, path } => {
                write!(
                    out,
                    "missing retained managed content at {}:{path}",
                    workspace_id.as_str()
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RewindLimitation {
    UnmanagedEffect { operation: String },
    ExternalEffect { operation: String },
    OutcomeUnknown { operation: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindChange {
    workspace_id: WorkspaceId,
    path: String,
    destination: Option<String>,
    operation: ManagedMutationOperation,
    requires_reconciliation: bool,
}

impl RewindChange {
    pub fn workspace_id(&self) -> &WorkspaceId {
        &self.workspace_id
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn operation(&self) -> ManagedMutationOperation {
        self.operation
    }

    pub fn requires_reconciliation(&self) -> bool {
        self.requires_reconciliation
    }

    pub fn destination(&self) -> Option<&str> {
        self.destination.as_deref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RewindPath {
    workspace_id: WorkspaceId,
    path: String,
}

impl RewindPath {
    pub fn workspace_id(&self) -> &WorkspaceId {
        &self.workspace_id
    }

    pub fn path(&self) -> &str {
        &self.path
    }
}

#[derive(Debug, Clone)]
pub struct RewindPlan {
    preview_id: String,
    child_session_id: SessionId,
    child_revision: Option<codepursuit_protocol::Revision>,
    child_state: Option<RewindState>,
    reviewed_stages: HashMap<WorkspaceMutationId, codepursuit_core::PlatformFileIdentityV1>,
    checkpoint: Checkpoint,
    changes: Vec<RewindChange>,
    blockers: Vec<RewindBlocker>,
    copies: BTreeMap<String, CasBlobReferenceV1>,
    limitations: Vec<RewindLimitation>,
    steps: Vec<PlannedInverse>,
    completed_paths: BTreeSet<(String, String)>,
    discarded_ledger_entries: u64,
}

impl RewindPlan {
    pub fn checkpoint(&self) -> &Checkpoint {
        &self.checkpoint
    }

    pub fn changes(&self) -> &[RewindChange] {
        &self.changes
    }

    pub fn blockers(&self) -> &[RewindBlocker] {
        &self.blockers
    }

    pub fn limitations(&self) -> &[RewindLimitation] {
        &self.limitations
    }

    pub fn coverage(&self) -> RewindCoverage {
        if !self.can_apply() {
            RewindCoverage::Blocked
        } else if self.limitations.is_empty() {
            RewindCoverage::Full
        } else {
            RewindCoverage::ManagedOnly
        }
    }

    pub fn discarded_ledger_entries(&self) -> u64 {
        self.discarded_ledger_entries
    }

    pub fn can_apply(&self) -> bool {
        self.blockers.is_empty() && matches!(self.child_state, None | Some(RewindState::Completed))
    }

    pub fn intervening_copy(&self, copy_id: &str) -> Option<&CasBlobReferenceV1> {
        self.copies.get(copy_id)
    }

    pub fn display_lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!("Session: {}", self.checkpoint.session_id().as_str()),
            format!(
                "Checkpoint: {} (revision {})",
                self.checkpoint.checkpoint_id().as_str(),
                self.checkpoint.revision().0
            ),
            format!(
                "Managed coverage: {}",
                rewind_coverage_label(self.coverage())
            ),
            "The parent keeps its conversation. The child starts at the checkpoint.".to_owned(),
            "Only listed managed files are affected. Git staging, process writes and external effects stay in place.".to_owned(),
            "Unmanaged Workspace coverage: not enumerated".to_owned(),
            format!(
                "Parent ledger entries excluded from the child: {}",
                self.discarded_ledger_entries
            ),
        ];
        if let Some(id) = self.existing_child_session_id() {
            lines.push(format!("Existing rewind child: {}", id.as_str()));
            for (workspace, path) in &self.completed_paths {
                lines.push(format!("Already restored: {workspace}:{path}"));
            }
            if let Some(state) = self.child_state {
                lines.push(format!("Recorded state: {}", rewind_state_label(state)));
                if state != RewindState::Completed {
                    lines.push(
                        "Check the child Session and unresolved paths before continuing."
                            .to_owned(),
                    );
                }
            }
        }
        for change in &self.changes {
            let label = if change.requires_reconciliation {
                "Check previous write"
            } else {
                "Change"
            };
            lines.push(match &change.destination {
                Some(destination) => format!(
                    "{label}: {} move {} → {destination}",
                    change.workspace_id.as_str(),
                    change.path
                ),
                None => format!(
                    "{label}: {} {} {}",
                    change.workspace_id.as_str(),
                    change.operation.as_str(),
                    change.path
                ),
            });
        }
        lines.extend(
            self.blockers
                .iter()
                .map(|blocker| format!("Blocker: {blocker}")),
        );
        for limitation in &self.limitations {
            lines.push(match limitation {
                RewindLimitation::UnmanagedEffect { operation } => {
                    format!("Limitation: unmanaged effect {operation}")
                }
                RewindLimitation::ExternalEffect { operation } => {
                    format!("Limitation: external effect {operation}")
                }
                RewindLimitation::OutcomeUnknown { operation } => {
                    format!("Limitation: unknown outcome for {operation}")
                }
            });
        }
        lines
    }
}

pub(crate) fn rewind_coverage_label(coverage: RewindCoverage) -> &'static str {
    match coverage {
        RewindCoverage::Full => "managed_full",
        RewindCoverage::ManagedOnly => "managed_only",
        RewindCoverage::Blocked => "blocked",
    }
}

pub(crate) fn rewind_state_label(state: RewindState) -> &'static str {
    match state {
        RewindState::Completed => "completed",
        RewindState::Conflict => "conflict",
        RewindState::RecoveryRequired => "recovery_required",
    }
}

#[derive(Debug, Clone)]
struct PlannedInverse {
    index: usize,
    workspace_id: WorkspaceId,
    path: WorkspaceRelativePathV1,
    destination: Option<WorkspaceRelativePathV1>,
    operation: ManagedMutationOperation,
    expected_base: Option<ExpectedWorkspaceBaseV1>,
    expected_source: Option<SemanticWorkspaceState>,
    expected_destination: Option<SemanticWorkspaceState>,
    proposed: Option<MutationBlobInput>,
    proposed_permissions: Option<u32>,
    backup: Option<MutationBlobInput>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SemanticWorkspaceState {
    Absent,
    Existing {
        content: CasBlobReferenceV1,
        permissions: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindState {
    Completed,
    Conflict,
    RecoveryRequired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindOutcome {
    child_session_id: SessionId,
    state: RewindState,
    managed_paths: usize,
    coverage: RewindCoverage,
    completed_paths: Vec<RewindPath>,
    unresolved_paths: Vec<RewindPath>,
}

impl RewindOutcome {
    pub fn child_session_id(&self) -> &SessionId {
        &self.child_session_id
    }

    pub fn state(&self) -> RewindState {
        self.state
    }

    pub fn managed_paths(&self) -> usize {
        self.managed_paths
    }

    pub fn coverage(&self) -> RewindCoverage {
        self.coverage
    }

    pub fn completed_paths(&self) -> &[RewindPath] {
        &self.completed_paths
    }

    pub fn unresolved_paths(&self) -> &[RewindPath] {
        &self.unresolved_paths
    }
}

#[derive(Debug)]
pub enum RewindError {
    Storage(SqliteJournalError),
    Workspace(WorkspaceFsError),
    Reducer(codepursuit_core::ReducerError),
    InvalidBranchState,
    PreviewChanged(Box<RewindPlan>),
    Blocked(Vec<RewindBlocker>),
}

impl fmt::Display for RewindError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(error) => write!(formatter, "rewind storage failed: {error}"),
            Self::Workspace(error) => {
                write!(formatter, "rewind Workspace inspection failed: {error}")
            }
            Self::Reducer(error) => write!(formatter, "rewind transition failed: {error}"),
            Self::InvalidBranchState => {
                write!(formatter, "rewind child Session has unexpected state")
            }
            Self::PreviewChanged(_) => write!(formatter, "the rewind plan changed after review"),
            Self::Blocked(blockers) => write!(
                formatter,
                "rewind has {} blocking conflict(s)",
                blockers.len()
            ),
        }
    }
}

impl Error for RewindError {}

impl From<SqliteJournalError> for RewindError {
    fn from(error: SqliteJournalError) -> Self {
        Self::Storage(error)
    }
}

impl From<WorkspaceFsError> for RewindError {
    fn from(error: WorkspaceFsError) -> Self {
        Self::Workspace(error)
    }
}

impl From<codepursuit_core::ReducerError> for RewindError {
    fn from(error: codepursuit_core::ReducerError) -> Self {
        Self::Reducer(error)
    }
}

pub fn dry_run_rewind(
    parent: &SqliteRuntimeJournal,
    checkpoint_id: &CheckpointId,
    cas_root: impl AsRef<Path>,
    workspaces: &[&ManagedWorkspace],
) -> Result<RewindPlan, RewindError> {
    build_plan(
        parent,
        checkpoint_id,
        cas_root.as_ref(),
        workspaces,
        review::rewind_child_id(parent, checkpoint_id),
        None,
    )
}

pub fn rewind_or_recover(
    database_path: impl AsRef<Path>,
    parent: &SqliteRuntimeJournal,
    checkpoint_id: &CheckpointId,
    child_session_id: SessionId,
    cas_root: impl AsRef<Path>,
    workspaces: &[&ManagedWorkspace],
) -> Result<RewindOutcome, RewindError> {
    let plan = review::preview_for_child(
        database_path.as_ref(),
        parent,
        checkpoint_id,
        child_session_id,
        cas_root.as_ref(),
        workspaces,
    )?;
    apply_plan(
        database_path.as_ref(),
        parent,
        plan,
        cas_root.as_ref(),
        workspaces,
    )
}

pub(crate) fn apply_plan(
    database_path: &Path,
    parent: &SqliteRuntimeJournal,
    plan: RewindPlan,
    cas_root: &Path,
    workspaces: &[&ManagedWorkspace],
) -> Result<RewindOutcome, RewindError> {
    if let Some(outcome) = plan.existing_outcome() {
        return Ok(outcome);
    }
    if !plan.can_apply() {
        return Err(RewindError::Blocked(plan.blockers));
    }
    let checkpoint_id = plan.checkpoint.checkpoint_id();
    let child_session_id = plan.child_session_id.clone();
    let collaboration_mode = parent
        .session_descriptor()
        .ok_or(SqliteJournalError::SessionDescriptorMissing)?
        .collaboration_mode();
    let mut child = SqliteRuntimeJournal::fork_from_checkpoint_for_rewind(
        database_path,
        checkpoint_id.clone(),
        child_session_id.clone(),
        collaboration_mode,
    )?;
    if child.projection().revision().0 != plan.child_revision.map_or(0, |revision| revision.0) {
        return Err(RewindError::InvalidBranchState);
    }
    ensure_rewind_turn(&mut child, checkpoint_id)?;
    let mut completed_paths = plan.completed_paths.clone();
    for (position, step) in plan.steps.iter().enumerate() {
        let workspace = workspaces
            .iter()
            .find(|workspace| workspace.binding().workspace_id() == &step.workspace_id)
            .copied()
            .ok_or(RewindError::Workspace(
                WorkspaceFsError::WorkspaceBindingMismatch,
            ))?;
        match execute_step(
            &mut child,
            cas_root,
            workspace,
            &child_session_id,
            step.index,
            step,
            &plan.reviewed_stages,
        )? {
            ManagedWriteOutcome::Finalized(_) | ManagedWriteOutcome::AlreadyFinalized(_) => {
                add_step_paths(step, &mut completed_paths);
            }
            failed => {
                let state = if matches!(failed, ManagedWriteOutcome::Conflict { .. }) {
                    finish_rewind_turn(&mut child, &child_session_id, false)?;
                    RewindState::Conflict
                } else {
                    RewindState::RecoveryRequired
                };
                for remaining in &plan.steps[position..] {
                    for path in std::iter::once(&remaining.path).chain(&remaining.destination) {
                        completed_paths.remove(&(
                            remaining.workspace_id.as_str().to_owned(),
                            path.as_str().to_owned(),
                        ));
                    }
                }
                return Ok(rewind_outcome(
                    child_session_id,
                    state,
                    &plan,
                    &completed_paths,
                ));
            }
        }
    }
    finish_rewind_turn(&mut child, &child_session_id, true)?;
    Ok(rewind_outcome(
        child_session_id,
        RewindState::Completed,
        &plan,
        &completed_paths,
    ))
}

fn path_values(paths: &BTreeSet<(String, String)>) -> Vec<RewindPath> {
    paths
        .iter()
        .map(|(workspace_id, path)| RewindPath {
            workspace_id: WorkspaceId::new(workspace_id.clone())
                .expect("Workspace ID came from a bound mutation"),
            path: path.clone(),
        })
        .collect()
}

fn rewind_outcome(
    child_session_id: SessionId,
    state: RewindState,
    plan: &RewindPlan,
    completed: &BTreeSet<(String, String)>,
) -> RewindOutcome {
    let mut all_paths = BTreeSet::new();
    for change in &plan.changes {
        all_paths.insert((change.workspace_id.as_str().to_owned(), change.path.clone()));
        if let Some(destination) = &change.destination {
            all_paths.insert((change.workspace_id.as_str().to_owned(), destination.clone()));
        }
    }
    let unresolved = all_paths.difference(completed).cloned().collect();
    RewindOutcome {
        child_session_id,
        state,
        managed_paths: completed.len(),
        coverage: plan.coverage(),
        completed_paths: path_values(completed),
        unresolved_paths: path_values(&unresolved),
    }
}

fn validate_workspace_set<'a>(
    checkpoint: &Checkpoint,
    workspaces: &[&'a ManagedWorkspace],
) -> Result<BTreeMap<String, &'a ManagedWorkspace>, RewindError> {
    if workspaces.len() != checkpoint.workspaces().len() {
        return Err(RewindError::Workspace(
            WorkspaceFsError::WorkspaceBindingMismatch,
        ));
    }
    let mut by_id = BTreeMap::new();
    for workspace in workspaces {
        if by_id
            .insert(
                workspace.binding().workspace_id().as_str().to_owned(),
                *workspace,
            )
            .is_some()
        {
            return Err(RewindError::Workspace(
                WorkspaceFsError::WorkspaceBindingMismatch,
            ));
        }
    }
    for binding in checkpoint.workspaces() {
        let Some(workspace) = by_id.get(binding.workspace_id().as_str()) else {
            return Err(RewindError::Workspace(
                WorkspaceFsError::WorkspaceBindingMismatch,
            ));
        };
        if workspace.binding() != binding {
            return Err(RewindError::Workspace(
                WorkspaceFsError::WorkspaceBindingMismatch,
            ));
        }
    }
    Ok(by_id)
}

fn build_plan(
    parent: &SqliteRuntimeJournal,
    checkpoint_id: &CheckpointId,
    cas_root: &Path,
    workspaces: &[&ManagedWorkspace],
    child_session_id: SessionId,
    child: Option<&SqliteRuntimeJournal>,
) -> Result<RewindPlan, RewindError> {
    let checkpoint = parent.checkpoint(checkpoint_id)?;
    let workspaces_by_id = validate_workspace_set(&checkpoint, workspaces)?;
    let frontier = usize::try_from(checkpoint.managed_mutation_count())
        .map_err(|_| RewindError::InvalidBranchState)?;
    let mutations = parent.projection().managed_mutations();
    let ledger_frontier = usize::try_from(checkpoint.ledger_entry_count())
        .map_err(|_| RewindError::InvalidBranchState)?;
    if frontier > mutations.len() || ledger_frontier > parent.ledger().len() {
        return Err(RewindError::InvalidBranchState);
    }

    let suffix = &mutations[frontier..];
    let stride = suffix
        .len()
        .checked_add(1)
        .ok_or(RewindError::InvalidBranchState)?;
    let mut grouped: BTreeMap<String, Vec<(usize, &ManagedMutationRecordV1)>> = BTreeMap::new();
    for (index, record) in suffix.iter().enumerate() {
        let workspace_id = record.workspace_id().as_str().to_owned();
        if !checkpoint
            .workspaces()
            .iter()
            .any(|binding| binding.workspace_id().as_str() == workspace_id.as_str())
        {
            return Err(RewindError::InvalidBranchState);
        }
        grouped
            .entry(workspace_id)
            .or_default()
            .push((index, record));
    }

    let mut changes = Vec::new();
    let mut blockers = Vec::new();
    let mut copies = BTreeMap::new();
    let mut steps = Vec::new();
    let mut completed_paths = BTreeSet::new();
    let covered_managed_mutations: Vec<&ManagedMutationRecordV1> = suffix
        .iter()
        .filter(|record| {
            parent
                .projection()
                .managed_mutation_status(record.mutation_id())
                == Some(ManagedMutationStatus::Finalized)
        })
        .collect();

    for (workspace_ordinal, binding) in checkpoint.workspaces().iter().enumerate() {
        let workspace_id = binding.workspace_id();
        let Some(workspace) = workspaces_by_id.get(workspace_id.as_str()).copied() else {
            return Err(RewindError::Workspace(
                WorkspaceFsError::WorkspaceBindingMismatch,
            ));
        };
        let Some(records) = grouped.get(workspace_id.as_str()) else {
            continue;
        };
        let root_base = workspace_ordinal
            .checked_mul(stride)
            .ok_or(RewindError::InvalidBranchState)?;
        // A new managed read can incorporate an outside edit. Check every
        // transition before collapsing a path to its first and last versions.
        let mut current = BTreeMap::new();
        let prior_blockers = blockers.len();
        for (_, record) in records {
            if parent
                .projection()
                .managed_mutation_status(record.mutation_id())
                != Some(ManagedMutationStatus::Finalized)
            {
                for path in
                    std::iter::once(record.relative_target()).chain(record.move_destination())
                {
                    current.remove(path.as_str());
                    blockers.push(RewindBlocker::UnsettledManagedMutation {
                        workspace_id: workspace_id.clone(),
                        path: path.as_str().to_owned(),
                    });
                }
                continue;
            }
            apply_record_semantics(record, &mut current, |path, previous, next| {
                let copy_before = record
                    .backup()
                    .filter(|backup| {
                        backup.sensitivity() != codepursuit_core::CasSensitivity::Sensitive
                    })
                    .filter(|_| record.relative_target().as_str() == path)
                    .map(|backup| {
                        let key = backup.digest().to_lower_hex();
                        copies.insert(key.clone(), backup.clone());
                        key
                    });
                blockers.push(RewindBlocker::InterveningChange {
                    workspace_id: workspace_id.clone(),
                    path: path.to_owned(),
                    previous_result: previous.describe(),
                    next_base: next.describe(),
                    copy_before,
                });
            })?;
        }
        if blockers.len() != prior_blockers {
            continue;
        }

        let local = if records
            .iter()
            .any(|(_, record)| record.operation() == ManagedMutationOperation::Move)
        {
            build_move_plan(
                parent, current, cas_root, workspace, child, records, root_base,
            )?
        } else {
            build_simple_plan(parent, cas_root, workspace, child, records, root_base)?
        };
        changes.extend(local.changes);
        blockers.extend(local.blockers);
        steps.extend(local.steps);
        completed_paths.extend(local.completed_paths);
    }

    let mut reviewed_stages = HashMap::new();
    let pending = review::inspect_pending(
        child,
        &workspaces_by_id,
        &mut blockers,
        &mut reviewed_stages,
    )?;
    let limitations =
        ledger_limitations(parent.ledger(), ledger_frontier, &covered_managed_mutations);
    Ok(RewindPlan {
        preview_id: review::preview_id(
            parent,
            &checkpoint,
            suffix,
            child,
            (&steps, &pending),
            &blockers,
            &limitations,
        ),
        child_session_id,
        child_revision: child.map(|journal| journal.projection().revision()),
        reviewed_stages,
        child_state: child.and_then(|child| {
            review::terminal_state(child, steps.is_empty() && blockers.is_empty())
        }),
        discarded_ledger_entries: (parent.ledger().len() - ledger_frontier) as u64,
        checkpoint,
        changes,
        blockers,
        copies,
        limitations,
        steps,
        completed_paths,
    })
}

struct WorkspacePlan {
    changes: Vec<RewindChange>,
    blockers: Vec<RewindBlocker>,
    steps: Vec<PlannedInverse>,
    completed_paths: BTreeSet<(String, String)>,
}

fn build_simple_plan(
    parent: &SqliteRuntimeJournal,
    cas_root: &Path,
    workspace: &ManagedWorkspace,
    child: Option<&SqliteRuntimeJournal>,
    suffix: &[(usize, &ManagedMutationRecordV1)],
    root_base: usize,
) -> Result<WorkspacePlan, RewindError> {
    let workspace_id = workspace.binding().workspace_id();
    let child_session = child.map_or("dry-run", |journal| {
        journal.projection().session_id().as_str()
    });
    let mut grouped: BTreeMap<String, Vec<&ManagedMutationRecordV1>> = BTreeMap::new();
    for (_, record) in suffix {
        grouped
            .entry(record.relative_target().as_str().to_owned())
            .or_default()
            .push(record);
    }

    let mut changes = Vec::new();
    let mut blockers = Vec::new();
    let mut steps = Vec::new();
    let mut completed_paths = BTreeSet::new();
    for (local_index, (path, records)) in grouped.into_iter().enumerate() {
        let index = root_base
            .checked_add(local_index)
            .ok_or(RewindError::InvalidBranchState)?;
        let first = records.first().expect("grouped mutations are non-empty");
        let last = records.last().expect("grouped mutations are non-empty");
        let mutation_id = rewind_id(child_session, "mutation", index, WorkspaceMutationId::new);
        if let Some(child) = child
            && let Some(record) = child
                .projection()
                .managed_mutations()
                .iter()
                .find(|record| record.mutation_id() == &mutation_id)
        {
            if record.workspace_id() != workspace_id
                || record.relative_target() != first.relative_target()
                || record.move_destination().is_some()
                || !matches_content(record.expected_base(), last.proposed())
                || ordinary_permissions(record.expected_base()) != result_permissions(last)
                || !matches_content(first.expected_base(), record.proposed())
                || ordinary_permissions(first.expected_base()) != result_permissions(record)
            {
                return Err(RewindError::InvalidBranchState);
            }
            if child.managed_mutation_status(&mutation_id) == Some(ManagedMutationStatus::Finalized)
            {
                completed_paths.insert((workspace_id.as_str().to_owned(), path));
                if needs_tool_outcome(child, record) {
                    steps.push(inverse_from_existing(index, record));
                }
            } else {
                steps.push(inverse_from_existing(index, record));
                changes.push(RewindChange {
                    workspace_id: workspace_id.clone(),
                    path,
                    destination: None,
                    operation: record.operation(),
                    requires_reconciliation: true,
                });
            }
            continue;
        }
        let observed = workspace.inspect_expected_base(last.relative_target())?;
        let expected_current = match last.operation() {
            ManagedMutationOperation::Create | ManagedMutationOperation::Replace => last.proposed(),
            ManagedMutationOperation::Delete => None,
            ManagedMutationOperation::Move => unreachable!("Move uses its own rewind planner"),
        };
        let observed_permissions = ordinary_permissions(&observed);
        let expected_current_permissions = result_permissions(last);
        let desired = first.expected_base();
        let desired_permissions = ordinary_permissions(desired);
        if (is_existing(desired) && desired_permissions.is_none())
            || (expected_current.is_some() && expected_current_permissions.is_none())
            || !matches_content(&observed, expected_current)
            || observed_permissions != expected_current_permissions
        {
            blockers.push(RewindBlocker::WorkspaceDrift {
                workspace_id: workspace_id.clone(),
                path,
            });
            continue;
        }
        if same_content_refs(expected_content(desired), observed_content(&observed))
            && observed_permissions == desired_permissions
        {
            continue;
        }
        let operation = match (desired, &observed) {
            (ExpectedWorkspaceBaseV1::Absent, ExpectedWorkspaceBaseV1::Existing { .. }) => {
                ManagedMutationOperation::Delete
            }
            (ExpectedWorkspaceBaseV1::Existing { .. }, ExpectedWorkspaceBaseV1::Absent) => {
                ManagedMutationOperation::Create
            }
            (
                ExpectedWorkspaceBaseV1::Existing { .. },
                ExpectedWorkspaceBaseV1::Existing { .. },
            ) => ManagedMutationOperation::Replace,
            (ExpectedWorkspaceBaseV1::Absent, ExpectedWorkspaceBaseV1::Absent) => continue,
        };
        let proposed = match desired {
            ExpectedWorkspaceBaseV1::Existing { content, .. } => {
                match blob_input(parent, cas_root, content) {
                    Ok(blob) => Some(blob),
                    Err(_) => {
                        blockers.push(RewindBlocker::MissingManagedContent {
                            workspace_id: workspace_id.clone(),
                            path,
                        });
                        continue;
                    }
                }
            }
            ExpectedWorkspaceBaseV1::Absent => None,
        };
        let backup = match &observed {
            ExpectedWorkspaceBaseV1::Existing { content, .. } => {
                match blob_input(parent, cas_root, content) {
                    Ok(blob) => Some(blob),
                    Err(_) => {
                        blockers.push(RewindBlocker::MissingManagedContent {
                            workspace_id: workspace_id.clone(),
                            path,
                        });
                        continue;
                    }
                }
            }
            ExpectedWorkspaceBaseV1::Absent => None,
        };
        changes.push(RewindChange {
            workspace_id: workspace_id.clone(),
            path: path.clone(),
            destination: None,
            operation,
            requires_reconciliation: false,
        });
        steps.push(PlannedInverse {
            index,
            workspace_id: workspace_id.clone(),
            path: WorkspaceRelativePathV1::new(path).expect("path came from a managed mutation"),
            destination: None,
            operation,
            expected_base: Some(observed),
            expected_source: None,
            expected_destination: None,
            proposed,
            proposed_permissions: desired_permissions,
            backup,
        });
    }
    Ok(WorkspacePlan {
        changes,
        blockers,
        steps,
        completed_paths,
    })
}

fn build_move_plan(
    parent: &SqliteRuntimeJournal,
    current: BTreeMap<String, SemanticWorkspaceState>,
    cas_root: &Path,
    workspace: &ManagedWorkspace,
    child: Option<&SqliteRuntimeJournal>,
    suffix: &[(usize, &ManagedMutationRecordV1)],
    root_base: usize,
) -> Result<WorkspacePlan, RewindError> {
    let workspace_id = workspace.binding().workspace_id();
    let child_session = child.map_or("dry-run", |journal| {
        journal.projection().session_id().as_str()
    });
    let mut blockers = Vec::new();
    let mut validation_state = current.clone();
    let mut planned_state = current;
    let mut pending_endpoints = BTreeSet::new();
    let mut saw_pending = false;
    let mut changes = Vec::new();
    let mut steps = Vec::new();
    let mut completed_paths = BTreeSet::new();

    for (local_index, original) in suffix.iter().rev() {
        let index = root_base
            .checked_add(*local_index)
            .ok_or(RewindError::InvalidBranchState)?;
        let original = *original;
        let mutation_id = rewind_id(child_session, "mutation", index, WorkspaceMutationId::new);
        let existing = child.and_then(|journal| {
            journal
                .projection()
                .managed_mutations()
                .iter()
                .find(|record| record.mutation_id() == &mutation_id)
        });
        if let Some(record) = existing {
            if record.workspace_id() != workspace_id
                || !inverse_matches_original(record, original)
                || !replay_inverse(record, &mut planned_state)?
            {
                blockers.push(RewindBlocker::WorkspaceDrift {
                    workspace_id: workspace_id.clone(),
                    path: original.relative_target().as_str().to_owned(),
                });
                continue;
            }
            let is_finalized = child.and_then(|journal| {
                journal
                    .projection()
                    .managed_mutation_status(record.mutation_id())
            }) == Some(ManagedMutationStatus::Finalized);
            if is_finalized {
                if saw_pending || !replay_inverse(record, &mut validation_state)? {
                    blockers.push(RewindBlocker::WorkspaceDrift {
                        workspace_id: workspace_id.clone(),
                        path: original.relative_target().as_str().to_owned(),
                    });
                }
                add_record_paths(record, &mut completed_paths);
                if child.is_some_and(|child| needs_tool_outcome(child, record)) {
                    steps.push(inverse_from_existing(index, record));
                }
                continue;
            } else {
                saw_pending = true;
                pending_endpoints.insert(record.relative_target().as_str().to_owned());
                if let Some(destination) = record.move_destination() {
                    pending_endpoints.insert(destination.as_str().to_owned());
                }
                steps.push(inverse_from_existing(index, record));
            }
            changes.push(RewindChange {
                workspace_id: workspace_id.clone(),
                path: record.relative_target().as_str().to_owned(),
                destination: record
                    .move_destination()
                    .map(|destination| destination.as_str().to_owned()),
                operation: record.operation(),
                requires_reconciliation: true,
            });
            continue;
        }

        let Some(step) = inverse_for_new_record(
            parent,
            cas_root,
            index,
            workspace_id,
            original,
            &planned_state,
        )?
        else {
            continue;
        };
        let change = RewindChange {
            workspace_id: workspace_id.clone(),
            path: step.path.as_str().to_owned(),
            destination: step
                .destination
                .as_ref()
                .map(|destination| destination.as_str().to_owned()),
            operation: step.operation,
            requires_reconciliation: false,
        };
        if !apply_inverse_semantics(&step, &mut planned_state) {
            blockers.push(RewindBlocker::WorkspaceDrift {
                workspace_id: workspace_id.clone(),
                path: original.relative_target().as_str().to_owned(),
            });
            continue;
        }
        steps.push(step);
        changes.push(change);
    }

    // A later inverse can still need a path touched by a completed move.
    // Only those dependencies must match. Leave all other completed paths alone.
    for change in &changes {
        for path in std::iter::once(&change.path).chain(change.destination.as_ref()) {
            completed_paths.remove(&(workspace_id.as_str().to_owned(), path.clone()));
        }
    }
    let mut initial = BTreeMap::new();
    for path in validation_state.keys() {
        if pending_endpoints.contains(path)
            || completed_paths.contains(&(workspace_id.as_str().to_owned(), path.clone()))
        {
            continue;
        }
        let target =
            WorkspaceRelativePathV1::new(path.as_str()).expect("path came from a managed mutation");
        let observed = workspace.inspect_expected_base(&target)?;
        let state = semantic_state_from_base(&observed);
        if !semantic_option_equal(state.as_ref(), validation_state.get(path)) {
            blockers.push(RewindBlocker::WorkspaceDrift {
                workspace_id: workspace_id.clone(),
                path: path.clone(),
            });
        }
        initial.insert(target, observed);
    }
    // Only the first use of an endpoint can rely on its original file identity.
    for step in &mut steps {
        // Finishing a recorded operation leaves its already published endpoints in place.
        if step.expected_source.is_none() {
            continue;
        }
        if let Some(base) = initial.remove(&step.path) {
            step.expected_base = Some(base);
        }
        if let Some(destination) = &step.destination {
            initial.remove(destination);
        }
    }

    Ok(WorkspacePlan {
        changes,
        blockers,
        steps,
        completed_paths,
    })
}

fn inverse_for_new_record(
    parent: &SqliteRuntimeJournal,
    cas_root: &Path,
    index: usize,
    workspace_id: &WorkspaceId,
    original: &ManagedMutationRecordV1,
    state: &BTreeMap<String, SemanticWorkspaceState>,
) -> Result<Option<PlannedInverse>, RewindError> {
    let path = original.relative_target().as_str();
    let before = state
        .get(path)
        .cloned()
        .ok_or(RewindError::InvalidBranchState)?;
    let original_base = semantic_state_from_base(original.expected_base())
        .ok_or(RewindError::InvalidBranchState)?;
    let original_content = |reference: Option<&CasBlobReferenceV1>| {
        reference
            .map(|reference| blob_input(parent, cas_root, reference))
            .transpose()
    };
    let (
        inverse_path,
        destination,
        operation,
        proposed,
        backup,
        proposed_permissions,
        expected_source,
        expected_destination,
    ) = match original.operation() {
        ManagedMutationOperation::Create => {
            let Some(content) = original.proposed() else {
                return Err(RewindError::InvalidBranchState);
            };
            let permissions =
                result_permissions(original).ok_or(RewindError::InvalidBranchState)?;
            let current = SemanticWorkspaceState::Existing {
                content: content.clone(),
                permissions,
            };
            if !semantic_equal(&before, &current) {
                return Err(RewindError::InvalidBranchState);
            }
            (
                original.relative_target().clone(),
                None,
                ManagedMutationOperation::Delete,
                None,
                original_content(Some(content))?,
                None,
                Some(current),
                None,
            )
        }
        ManagedMutationOperation::Replace => {
            let Some(content) = original.proposed() else {
                return Err(RewindError::InvalidBranchState);
            };
            let permissions =
                result_permissions(original).ok_or(RewindError::InvalidBranchState)?;
            let current = SemanticWorkspaceState::Existing {
                content: content.clone(),
                permissions,
            };
            if !semantic_equal(&before, &current) {
                return Err(RewindError::InvalidBranchState);
            }
            let desired_content = expected_content(original.expected_base())
                .ok_or(RewindError::InvalidBranchState)?;
            if same_content_refs(Some(desired_content), Some(content))
                && semantic_equal(&original_base, &current)
            {
                return Ok(None);
            }
            (
                original.relative_target().clone(),
                None,
                ManagedMutationOperation::Replace,
                original_content(Some(
                    original.backup().ok_or(RewindError::InvalidBranchState)?,
                ))?,
                original_content(Some(content))?,
                ordinary_permissions(original.expected_base()),
                Some(current),
                None,
            )
        }
        ManagedMutationOperation::Delete => {
            if before != SemanticWorkspaceState::Absent {
                return Err(RewindError::InvalidBranchState);
            }
            (
                original.relative_target().clone(),
                None,
                ManagedMutationOperation::Create,
                original_content(Some(
                    original.backup().ok_or(RewindError::InvalidBranchState)?,
                ))?,
                None,
                ordinary_permissions(original.expected_base()),
                Some(SemanticWorkspaceState::Absent),
                None,
            )
        }
        ManagedMutationOperation::Move => {
            let destination = original
                .move_destination()
                .ok_or(RewindError::InvalidBranchState)?;
            if !semantic_equal(&before, &SemanticWorkspaceState::Absent)
                || !state
                    .get(destination.as_str())
                    .is_some_and(|current| semantic_equal(current, &original_base))
            {
                return Err(RewindError::InvalidBranchState);
            }
            (
                destination.clone(),
                Some(original.relative_target().clone()),
                ManagedMutationOperation::Move,
                None,
                original_content(Some(
                    original.backup().ok_or(RewindError::InvalidBranchState)?,
                ))?,
                None,
                Some(original_base),
                Some(SemanticWorkspaceState::Absent),
            )
        }
    };
    Ok(Some(PlannedInverse {
        index,
        workspace_id: workspace_id.clone(),
        path: inverse_path,
        destination,
        operation,
        expected_base: None,
        expected_source,
        expected_destination,
        proposed,
        proposed_permissions,
        backup,
    }))
}

fn semantic_state_from_base(base: &ExpectedWorkspaceBaseV1) -> Option<SemanticWorkspaceState> {
    match base {
        ExpectedWorkspaceBaseV1::Absent => Some(SemanticWorkspaceState::Absent),
        ExpectedWorkspaceBaseV1::Existing { identity, content } => {
            Some(SemanticWorkspaceState::Existing {
                content: content.clone(),
                permissions: ManagedWorkspace::ordinary_permissions_from_identity(identity)?,
            })
        }
    }
}

fn semantic_equal(left: &SemanticWorkspaceState, right: &SemanticWorkspaceState) -> bool {
    match (left, right) {
        (SemanticWorkspaceState::Absent, SemanticWorkspaceState::Absent) => true,
        (
            SemanticWorkspaceState::Existing {
                content: left_content,
                permissions: left_permissions,
            },
            SemanticWorkspaceState::Existing {
                content: right_content,
                permissions: right_permissions,
            },
        ) => {
            left_permissions == right_permissions
                && same_content_refs(Some(left_content), Some(right_content))
        }
        _ => false,
    }
}

fn semantic_option_equal(
    left: Option<&SemanticWorkspaceState>,
    right: Option<&SemanticWorkspaceState>,
) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => semantic_equal(left, right),
        (None, None) => true,
        _ => false,
    }
}

impl SemanticWorkspaceState {
    fn describe(&self) -> String {
        match self {
            Self::Absent => "absent".to_owned(),
            Self::Existing {
                content,
                permissions,
            } => {
                let digest = content.digest().to_lower_hex();
                format!(
                    "{} B, mode {permissions:04o}, sha256 {}",
                    content.size_bytes(),
                    &digest[..12]
                )
            }
        }
    }
}

fn replay_inverse(
    record: &ManagedMutationRecordV1,
    state: &mut BTreeMap<String, SemanticWorkspaceState>,
) -> Result<bool, RewindError> {
    let mut continuous = true;
    apply_record_semantics(record, state, |_, _, _| continuous = false)?;
    Ok(continuous)
}

fn apply_record_semantics(
    record: &ManagedMutationRecordV1,
    state: &mut BTreeMap<String, SemanticWorkspaceState>,
    mut on_change: impl FnMut(&str, &SemanticWorkspaceState, &SemanticWorkspaceState),
) -> Result<(), RewindError> {
    let path = record.relative_target().as_str();
    let before =
        semantic_state_from_base(record.expected_base()).ok_or(RewindError::InvalidBranchState)?;
    let mut update = |path: &str, expected: &SemanticWorkspaceState, result| {
        if let Some(previous) = state.insert(path.to_owned(), result)
            && !semantic_equal(&previous, expected)
        {
            on_change(path, &previous, expected);
        }
    };
    match record.operation() {
        ManagedMutationOperation::Create | ManagedMutationOperation::Replace => {
            update(
                path,
                &before,
                SemanticWorkspaceState::Existing {
                    content: record
                        .proposed()
                        .ok_or(RewindError::InvalidBranchState)?
                        .clone(),
                    permissions: result_permissions(record)
                        .ok_or(RewindError::InvalidBranchState)?,
                },
            );
        }
        ManagedMutationOperation::Delete => {
            update(path, &before, SemanticWorkspaceState::Absent);
        }
        ManagedMutationOperation::Move => {
            let destination = record
                .move_destination()
                .ok_or(RewindError::InvalidBranchState)?;
            update(path, &before, SemanticWorkspaceState::Absent);
            update(
                destination.as_str(),
                &SemanticWorkspaceState::Absent,
                before,
            );
        }
    }
    Ok(())
}

fn apply_inverse_semantics(
    step: &PlannedInverse,
    state: &mut BTreeMap<String, SemanticWorkspaceState>,
) -> bool {
    let Some(expected_source) = &step.expected_source else {
        return false;
    };
    let Some(current_source) = state.get(step.path.as_str()) else {
        return false;
    };
    if !semantic_equal(current_source, expected_source) {
        return false;
    }
    if let Some(destination) = &step.destination {
        let Some(expected_destination) = &step.expected_destination else {
            return false;
        };
        let Some(current_destination) = state.get(destination.as_str()) else {
            return false;
        };
        if !semantic_equal(current_destination, expected_destination) {
            return false;
        }
    }
    match step.operation {
        ManagedMutationOperation::Create | ManagedMutationOperation::Replace => {
            let (Some(content), Some(permissions)) = (
                step.proposed.as_ref().map(MutationBlobInput::reference),
                step.proposed_permissions,
            ) else {
                return false;
            };
            state.insert(
                step.path.as_str().to_owned(),
                SemanticWorkspaceState::Existing {
                    content,
                    permissions,
                },
            );
        }
        ManagedMutationOperation::Delete => {
            state.insert(
                step.path.as_str().to_owned(),
                SemanticWorkspaceState::Absent,
            );
        }
        ManagedMutationOperation::Move => {
            let Some(destination) = &step.destination else {
                return false;
            };
            state.insert(
                step.path.as_str().to_owned(),
                SemanticWorkspaceState::Absent,
            );
            state.insert(destination.as_str().to_owned(), expected_source.clone());
        }
    }
    true
}

fn inverse_matches_original(
    inverse: &ManagedMutationRecordV1,
    original: &ManagedMutationRecordV1,
) -> bool {
    match original.operation() {
        ManagedMutationOperation::Create => {
            inverse.operation() == ManagedMutationOperation::Delete
                && inverse.relative_target() == original.relative_target()
                && inverse.move_destination().is_none()
        }
        ManagedMutationOperation::Replace => {
            inverse.operation() == ManagedMutationOperation::Replace
                && inverse.relative_target() == original.relative_target()
                && inverse.move_destination().is_none()
        }
        ManagedMutationOperation::Delete => {
            inverse.operation() == ManagedMutationOperation::Create
                && inverse.relative_target() == original.relative_target()
                && inverse.move_destination().is_none()
        }
        ManagedMutationOperation::Move => {
            inverse.operation() == ManagedMutationOperation::Move
                && inverse.relative_target()
                    == original.move_destination().expect("move has destination")
                && inverse.move_destination() == Some(original.relative_target())
        }
    }
}

fn add_record_paths(record: &ManagedMutationRecordV1, paths: &mut BTreeSet<(String, String)>) {
    let workspace_id = record.workspace_id().as_str().to_owned();
    paths.insert((
        workspace_id.clone(),
        record.relative_target().as_str().to_owned(),
    ));
    if let Some(destination) = record.move_destination() {
        paths.insert((workspace_id, destination.as_str().to_owned()));
    }
}

// The file can be durably finalized one commit before the tool result.
// Reconcile that result through the same managed write without writing again.
fn needs_tool_outcome(child: &SqliteRuntimeJournal, record: &ManagedMutationRecordV1) -> bool {
    rewind_tool_call(child, record.tool_intent().tool_call_id())
        .is_some_and(|call| call.committed_outcome().is_none())
}

fn inverse_from_existing(index: usize, record: &ManagedMutationRecordV1) -> PlannedInverse {
    PlannedInverse {
        index,
        workspace_id: record.workspace_id().clone(),
        path: record.relative_target().clone(),
        destination: record.move_destination().cloned(),
        operation: record.operation(),
        expected_base: Some(record.expected_base().clone()),
        expected_source: None,
        expected_destination: None,
        proposed: None,
        proposed_permissions: record.proposed_permissions(),
        backup: None,
    }
}

fn is_existing(base: &ExpectedWorkspaceBaseV1) -> bool {
    matches!(base, ExpectedWorkspaceBaseV1::Existing { .. })
}

fn ordinary_permissions(base: &ExpectedWorkspaceBaseV1) -> Option<u32> {
    match base {
        ExpectedWorkspaceBaseV1::Absent => None,
        ExpectedWorkspaceBaseV1::Existing { identity, .. } => {
            ManagedWorkspace::ordinary_permissions_from_identity(identity)
        }
    }
}

fn result_permissions(record: &ManagedMutationRecordV1) -> Option<u32> {
    match record.operation() {
        ManagedMutationOperation::Create => Some(record.proposed_permissions().unwrap_or(0o600)),
        ManagedMutationOperation::Replace => record
            .proposed_permissions()
            .or_else(|| ordinary_permissions(record.expected_base())),
        ManagedMutationOperation::Delete => None,
        ManagedMutationOperation::Move => None,
    }
}

fn blob_input(
    journal: &SqliteRuntimeJournal,
    cas_root: &Path,
    reference: &CasBlobReferenceV1,
) -> Result<MutationBlobInput, SqliteJournalError> {
    MutationBlobInput::new(
        journal.read_cas_blob(cas_root, reference)?,
        reference.media_type(),
        reference.sensitivity(),
    )
    .map_err(|error| SqliteJournalError::Codec {
        detail: error.to_string(),
    })
}

fn matches_content(
    observed: &ExpectedWorkspaceBaseV1,
    expected: Option<&CasBlobReferenceV1>,
) -> bool {
    match (observed, expected) {
        (ExpectedWorkspaceBaseV1::Absent, None) => true,
        (ExpectedWorkspaceBaseV1::Existing { content, .. }, Some(expected)) => {
            same_content_refs(Some(content), Some(expected))
        }
        _ => false,
    }
}

fn expected_content(base: &ExpectedWorkspaceBaseV1) -> Option<&CasBlobReferenceV1> {
    match base {
        ExpectedWorkspaceBaseV1::Absent => None,
        ExpectedWorkspaceBaseV1::Existing { content, .. } => Some(content),
    }
}

fn observed_content(base: &ExpectedWorkspaceBaseV1) -> Option<&CasBlobReferenceV1> {
    expected_content(base)
}

fn same_content_refs(
    left: Option<&CasBlobReferenceV1>,
    right: Option<&CasBlobReferenceV1>,
) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.digest() == right.digest() && left.size_bytes() == right.size_bytes()
        }
        _ => false,
    }
}

fn ledger_limitations(
    ledger: &[SemanticLedgerEntry],
    frontier: usize,
    managed_mutations: &[&ManagedMutationRecordV1],
) -> Vec<RewindLimitation> {
    let suffix = &ledger[frontier..];
    let intents = suffix
        .iter()
        .filter_map(|entry| match entry {
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id,
                attempt_id,
                tool_call_id,
                intent,
                ..
            } => Some(((turn_id, attempt_id, tool_call_id), intent)),
            _ => None,
        })
        .collect::<HashMap<_, _>>();
    let mut local_shells = Vec::new();
    let mut local_shell_indexes = HashMap::new();
    for entry in suffix {
        match entry {
            SemanticLedgerEntry::LocalShellStarted { shell } => {
                let index = local_shells.len();
                local_shell_indexes.insert(shell.turn_id.clone(), index);
                local_shells.push((shell.turn_id.clone(), None));
            }
            SemanticLedgerEntry::LocalShellOutcomeCommitted { shell } => {
                if let Some(index) = local_shell_indexes.get(&shell.turn_id).copied() {
                    local_shells[index].1 = Some(shell.outcome);
                }
            }
            _ => {}
        }
    }
    let mut limitations = Vec::new();
    for (_, outcome) in local_shells {
        limitations.push(
            if outcome.is_none_or(|outcome| outcome == EffectOutcome::OutcomeUnknown) {
                RewindLimitation::OutcomeUnknown {
                    operation: "local shell command".to_owned(),
                }
            } else {
                RewindLimitation::UnmanagedEffect {
                    operation: "local shell command".to_owned(),
                }
            },
        );
    }
    for entry in suffix {
        let SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id,
            attempt_id,
            tool_call_id,
            outcome,
            ..
        } = entry
        else {
            continue;
        };
        let Some(intent) = intents.get(&(turn_id, attempt_id, tool_call_id)) else {
            continue;
        };
        let has_managed_record = managed_mutations.iter().any(|record| {
            let binding = record.tool_intent();
            binding.turn_id() == turn_id
                && binding.attempt_id() == attempt_id
                && binding.tool_call_id() == tool_call_id
                && binding.intent_digest() == intent.digest()
        });
        if intent.normalized_operation() == MANAGED_MUTATION_OPERATION_NAME_V1 && has_managed_record
        {
            continue;
        }
        if outcome_unknown(outcome) {
            limitations.push(RewindLimitation::OutcomeUnknown {
                operation: intent.normalized_operation().to_owned(),
            });
        } else if (outcome_applied(outcome)
            || (intent.normalized_operation() == crate::tools::PROCESS_RUN_OPERATION
                && process_outcome_may_have_effect(outcome)))
            && !is_builtin_local_read_query(intent)
        {
            limitations.push(if intent.egress_destinations().is_empty() {
                RewindLimitation::UnmanagedEffect {
                    operation: intent.normalized_operation().to_owned(),
                }
            } else {
                RewindLimitation::ExternalEffect {
                    operation: intent.normalized_operation().to_owned(),
                }
            });
        }
    }
    limitations
}

fn process_outcome_may_have_effect(outcome: &CanonicalToolOutcome) -> bool {
    let may_have_effect = |outcome| {
        matches!(
            outcome,
            EffectOutcome::Applied
                | EffectOutcome::Failed
                | EffectOutcome::Cancelled
                | EffectOutcome::TimedOut
                | EffectOutcome::OutcomeUnknown
        )
    };
    match outcome {
        CanonicalToolOutcome::Effect(effect) => may_have_effect(effect.outcome),
        CanonicalToolOutcome::Effects(effects) => effects.effects().iter().any(|effect| {
            matches!(effect, EffectDisposition::Observed(observed) if may_have_effect(observed.outcome))
        }),
        CanonicalToolOutcome::NotExecuted(_) => false,
    }
}

fn is_builtin_local_read_query(intent: &ToolIntent) -> bool {
    intent.principal().kind() == ToolPrincipalKind::Builtin
        && intent.principal().id() == codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1
        && intent.egress_destinations().is_empty()
        && matches!(
            intent.normalized_operation(),
            crate::tools::WORKSPACE_READ_OPERATION
                | crate::tools::WORKSPACE_LIST_OPERATION
                | crate::tools::WORKSPACE_GLOB_OPERATION
                | crate::tools::WORKSPACE_SEARCH_OPERATION
                | crate::tools::GIT_STATUS_OPERATION
                | crate::tools::GIT_DIFF_OPERATION
                | crate::tools::GIT_READ_FILE_OPERATION
                | crate::tools::GIT_GLOB_OPERATION
        )
}

fn outcome_unknown(outcome: &CanonicalToolOutcome) -> bool {
    match outcome {
        CanonicalToolOutcome::Effect(effect) => effect.outcome == EffectOutcome::OutcomeUnknown,
        CanonicalToolOutcome::Effects(effects) => effects.effects().iter().any(|effect| {
            matches!(effect, EffectDisposition::Observed(observed) if observed.outcome == EffectOutcome::OutcomeUnknown)
        }),
        CanonicalToolOutcome::NotExecuted(_) => false,
    }
}

fn outcome_applied(outcome: &CanonicalToolOutcome) -> bool {
    match outcome {
        CanonicalToolOutcome::Effect(effect) => effect.outcome == EffectOutcome::Applied,
        CanonicalToolOutcome::Effects(effects) => effects.effects().iter().any(|effect| {
            matches!(effect, EffectDisposition::Observed(observed) if observed.outcome == EffectOutcome::Applied)
        }),
        CanonicalToolOutcome::NotExecuted(_) => false,
    }
}

fn ensure_rewind_turn(
    journal: &mut SqliteRuntimeJournal,
    checkpoint_id: &CheckpointId,
) -> Result<(), RewindError> {
    let session = journal.projection().session_id().clone();
    let turn_id = rewind_named_id(session.as_str(), "turn", TurnId::new);
    let attempt_id = rewind_attempt_id(&session);
    if journal.projection().current_turn().is_none() {
        commit_action(
            journal,
            rewind_named_id(session.as_str(), "start-turn", CommandId::new),
            ReducerAction::StartTurn {
                turn_id: turn_id.clone(),
            },
            vec![SemanticLedgerEntry::UserInputAccepted {
                attachments: Vec::new(),
                turn_id: turn_id.clone(),
                source: codepursuit_core::TurnInputSource::User,
                input: format!("rewind to checkpoint {}", checkpoint_id.as_str()),
            }],
        )?;
    }
    let turn = journal
        .projection()
        .current_turn()
        .ok_or(RewindError::InvalidBranchState)?;
    if turn.id() != &turn_id {
        return Err(RewindError::InvalidBranchState);
    }
    if turn.terminal().is_some() {
        return Ok(());
    }
    if turn.attempts().is_empty() {
        commit_action(
            journal,
            rewind_named_id(session.as_str(), "start-attempt", CommandId::new),
            ReducerAction::StartModelAttempt { attempt_id },
            Vec::new(),
        )?;
    } else if turn.attempts()[0].id() != &attempt_id {
        return Err(RewindError::InvalidBranchState);
    }
    Ok(())
}

fn execute_step(
    journal: &mut SqliteRuntimeJournal,
    cas_root: &Path,
    workspace: &ManagedWorkspace,
    session_id: &SessionId,
    index: usize,
    step: &PlannedInverse,
    reviewed_stages: &HashMap<WorkspaceMutationId, codepursuit_core::PlatformFileIdentityV1>,
) -> Result<ManagedWriteOutcome, RewindError> {
    if workspace.binding().workspace_id() != &step.workspace_id {
        return Err(RewindError::Workspace(
            WorkspaceFsError::WorkspaceBindingMismatch,
        ));
    }
    let turn_id = rewind_named_id(session_id.as_str(), "turn", TurnId::new);
    let attempt_id = rewind_attempt_id(session_id);
    let tool_call_id = rewind_id(session_id.as_str(), "call", index, ToolCallId::new);
    let effect_id = rewind_id(session_id.as_str(), "effect", index, EffectId::new);
    let mutation_id = rewind_id(
        session_id.as_str(),
        "mutation",
        index,
        WorkspaceMutationId::new,
    );
    let existing_record = journal
        .projection()
        .managed_mutations()
        .iter()
        .find(|record| record.mutation_id() == &mutation_id)
        .cloned();
    let expected_base = if existing_record.is_some() {
        None
    } else {
        Some(fresh_inverse_base(workspace, step)?)
    };
    let provisional = if let Some(expected_base) = expected_base.as_ref() {
        Some(prepare_inverse_request(
            step,
            mutation_id.clone(),
            step.workspace_id.clone(),
            expected_base.clone(),
            ToolIntentBindingV1::new(
                session_id.clone(),
                turn_id.clone(),
                attempt_id.clone(),
                tool_call_id.clone(),
                codepursuit_core::IntentDigest::new("rewind-placeholder")
                    .expect("static digest is valid"),
                effect_id.clone(),
            ),
        )?)
    } else {
        None
    };
    let canonical_arguments = existing_record.as_ref().map_or_else(
        || {
            provisional
                .as_ref()
                .expect("new rewind step has a provisional request")
                .record()
                .canonical_intent_arguments()
        },
        ManagedMutationRecordV1::canonical_intent_arguments,
    );
    let resources = if step.operation == ManagedMutationOperation::Move {
        let destination = step
            .destination
            .as_ref()
            .ok_or(RewindError::InvalidBranchState)?;
        vec![
            crate::tools::workspace_resource(
                &step.workspace_id,
                step.path.as_str(),
                "managed-move-source",
            ),
            crate::tools::workspace_resource(
                &step.workspace_id,
                destination.as_str(),
                "managed-move-destination",
            ),
        ]
    } else {
        vec![crate::tools::workspace_resource(
            &step.workspace_id,
            step.path.as_str(),
            if step.operation == ManagedMutationOperation::Delete {
                "managed-delete"
            } else {
                "managed-write"
            },
        )]
    };
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        ToolPrincipal::new(
            ToolPrincipalKind::Builtin,
            LOCAL_REWIND_PRINCIPAL_ID,
            workspace.binding().workspace_id().clone(),
        )
        .expect("static rewind principal is valid"),
        MANAGED_MUTATION_OPERATION_NAME_V1,
        canonical_arguments,
        resources,
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id.clone(),
            EffectRecovery::ManualRecovery,
        )],
    )
    .map_err(|error| {
        RewindError::Storage(SqliteJournalError::Codec {
            detail: error.to_string(),
        })
    })?;
    let request = match expected_base {
        Some(expected_base) => Some(prepare_inverse_request(
            step,
            mutation_id.clone(),
            step.workspace_id.clone(),
            expected_base,
            ToolIntentBindingV1::new(
                session_id.clone(),
                turn_id.clone(),
                attempt_id.clone(),
                tool_call_id.clone(),
                intent.digest().clone(),
                effect_id.clone(),
            ),
        )?),
        None => None,
    };
    ensure_tool_pipeline(
        journal,
        session_id,
        index,
        &turn_id,
        &attempt_id,
        &tool_call_id,
        &effect_id,
        &intent,
    )?;
    if existing_record.is_none() {
        journal.prepare_managed_mutation(
            cas_root,
            rewind_id(
                session_id.as_str(),
                "prepare-mutation-command",
                index,
                CommandId::new,
            ),
            journal.projection().revision(),
            request
                .as_ref()
                .expect("new rewind step has a prepare request"),
        )?;
    }
    ManagedWriteRuntime::execute_with_stage(
        journal,
        cas_root,
        workspace,
        &mutation_id,
        &managed_commands(session_id, index),
        reviewed_stages.get(&mutation_id),
        None,
    )
    .map_err(|error| match error {
        crate::ManagedWriteError::Storage(error) => RewindError::Storage(error),
        crate::ManagedWriteError::Platform(error) => RewindError::Workspace(error),
        crate::ManagedWriteError::Reducer(error) => RewindError::Reducer(error),
        _ => RewindError::InvalidBranchState,
    })
}

fn fresh_inverse_base(
    workspace: &ManagedWorkspace,
    step: &PlannedInverse,
) -> Result<ExpectedWorkspaceBaseV1, RewindError> {
    let Some(expected_source) = &step.expected_source else {
        return step
            .expected_base
            .clone()
            .ok_or(RewindError::InvalidBranchState);
    };
    let observed_source = workspace.inspect_expected_base(&step.path)?;
    let Some(observed_semantics) = semantic_state_from_base(&observed_source) else {
        return Err(RewindError::Blocked(vec![RewindBlocker::WorkspaceDrift {
            workspace_id: step.workspace_id.clone(),
            path: step.path.as_str().to_owned(),
        }]));
    };
    if step
        .expected_base
        .as_ref()
        .is_some_and(|base| base != &observed_source)
        || !semantic_equal(&observed_semantics, expected_source)
    {
        return Err(RewindError::Blocked(vec![RewindBlocker::WorkspaceDrift {
            workspace_id: step.workspace_id.clone(),
            path: step.path.as_str().to_owned(),
        }]));
    }
    match (&step.destination, &step.expected_destination) {
        (Some(destination), Some(expected_destination)) => {
            let observed_destination = workspace.inspect_expected_base(destination)?;
            let Some(observed_semantics) = semantic_state_from_base(&observed_destination) else {
                return Err(RewindError::Blocked(vec![RewindBlocker::WorkspaceDrift {
                    workspace_id: step.workspace_id.clone(),
                    path: destination.as_str().to_owned(),
                }]));
            };
            if !semantic_equal(&observed_semantics, expected_destination) {
                return Err(RewindError::Blocked(vec![RewindBlocker::WorkspaceDrift {
                    workspace_id: step.workspace_id.clone(),
                    path: destination.as_str().to_owned(),
                }]));
            }
        }
        (None, None) => {}
        _ => return Err(RewindError::InvalidBranchState),
    }
    Ok(observed_source)
}

fn prepare_inverse_request(
    step: &PlannedInverse,
    mutation_id: WorkspaceMutationId,
    workspace_id: codepursuit_protocol::WorkspaceId,
    expected_base: ExpectedWorkspaceBaseV1,
    tool_intent: ToolIntentBindingV1,
) -> Result<PrepareMutationRequest, RewindError> {
    let request = match step.operation {
        ManagedMutationOperation::Move => PrepareMutationRequest::new_move(
            mutation_id,
            workspace_id,
            step.path.clone(),
            step.destination
                .clone()
                .ok_or(RewindError::InvalidBranchState)?,
            expected_base,
            step.backup.clone().ok_or(RewindError::InvalidBranchState)?,
            tool_intent,
        ),
        _ => {
            if step.destination.is_some() {
                return Err(RewindError::InvalidBranchState);
            }
            PrepareMutationRequest::new(
                mutation_id,
                workspace_id,
                step.path.clone(),
                step.operation,
                expected_base,
                step.proposed.clone(),
                step.backup.clone(),
                tool_intent,
            )
        }
    }
    .and_then(|request| with_proposed_permissions(request, step.proposed_permissions))
    .map_err(|error| {
        RewindError::Storage(SqliteJournalError::Codec {
            detail: error.to_string(),
        })
    })?;
    Ok(request)
}

fn add_step_paths(step: &PlannedInverse, paths: &mut BTreeSet<(String, String)>) {
    let workspace_id = step.workspace_id.as_str().to_owned();
    paths.insert((workspace_id.clone(), step.path.as_str().to_owned()));
    if let Some(destination) = &step.destination {
        paths.insert((workspace_id, destination.as_str().to_owned()));
    }
}

fn with_proposed_permissions(
    request: PrepareMutationRequest,
    permissions: Option<u32>,
) -> Result<PrepareMutationRequest, codepursuit_core::InvalidManagedMutation> {
    match permissions {
        Some(permissions) => request.with_proposed_permissions(permissions),
        None => Ok(request),
    }
}

#[allow(clippy::too_many_arguments)]
fn ensure_tool_pipeline(
    journal: &mut SqliteRuntimeJournal,
    session_id: &SessionId,
    index: usize,
    turn_id: &TurnId,
    attempt_id: &ModelAttemptId,
    tool_call_id: &ToolCallId,
    effect_id: &EffectId,
    intent: &ToolIntent,
) -> Result<(), RewindError> {
    if rewind_tool_call(journal, tool_call_id).is_none() {
        commit_action(
            journal,
            rewind_id(
                session_id.as_str(),
                "proposal-command",
                index,
                CommandId::new,
            ),
            ReducerAction::RecordToolProposal {
                attempt_id: attempt_id.clone(),
                proposal: ToolProposal::new(
                    tool_call_id.clone(),
                    MANAGED_MUTATION_OPERATION_NAME_V1,
                    intent.normalized_arguments(),
                )
                .map_err(|_| RewindError::InvalidBranchState)?,
            },
            Vec::new(),
        )?;
    }
    if rewind_tool_call(journal, tool_call_id)
        .and_then(|call| call.intent().cloned())
        .is_none()
    {
        let proposal = rewind_tool_call(journal, tool_call_id)
            .expect("the rewind proposal was just durably recorded")
            .proposal()
            .clone();
        commit_action(
            journal,
            rewind_id(session_id.as_str(), "intent-command", index, CommandId::new),
            ReducerAction::RecordToolIntent {
                attempt_id: attempt_id.clone(),
                intent: intent.clone(),
            },
            vec![SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                proposal,
                intent: intent.clone(),
            }],
        )?;
    }
    if rewind_tool_call(journal, tool_call_id)
        .and_then(|call| call.authorization())
        .is_none()
    {
        commit_action(
            journal,
            rewind_id(
                session_id.as_str(),
                "authorization-command",
                index,
                CommandId::new,
            ),
            ReducerAction::ResolveToolAuthorization {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                decision: AuthorizationDecision::Allowed,
            },
            Vec::new(),
        )?;
    }
    let approval_id = rewind_id(session_id.as_str(), "approval", index, ApprovalId::new);
    if rewind_tool_call(journal, tool_call_id)
        .and_then(|call| call.approval().cloned())
        .is_none()
    {
        commit_action(
            journal,
            rewind_id(
                session_id.as_str(),
                "approval-request-command",
                index,
                CommandId::new,
            ),
            ReducerAction::RequestToolApproval {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                approval_id: approval_id.clone(),
            },
            Vec::new(),
        )?;
    }
    if rewind_tool_call(journal, tool_call_id)
        .and_then(|call| call.approval().and_then(ApprovalState::decision))
        .is_none()
    {
        commit_action(
            journal,
            rewind_id(
                session_id.as_str(),
                "approval-resolve-command",
                index,
                CommandId::new,
            ),
            ReducerAction::ResolveToolApproval {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                approval_id: approval_id.clone(),
                decision: ApprovalDecision::AllowOnce,
                rejection_note: None,
            },
            vec![SemanticLedgerEntry::ApprovalResolved {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                approval_id,
                decision: ApprovalDecision::AllowOnce,
                rejection_note: None,
            }],
        )?;
    }
    if rewind_tool_call(journal, tool_call_id).is_some_and(|call| call.effects().is_empty()) {
        commit_action(
            journal,
            rewind_id(
                session_id.as_str(),
                "effect-prepare-command",
                index,
                CommandId::new,
            ),
            ReducerAction::PrepareToolEffect {
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                intent_digest: intent.digest().clone(),
                effect_id: effect_id.clone(),
            },
            Vec::new(),
        )?;
    }
    Ok(())
}

fn rewind_tool_call(
    journal: &SqliteRuntimeJournal,
    tool_call_id: &ToolCallId,
) -> Option<codepursuit_core::ToolCallState> {
    journal
        .projection()
        .current_attempt()
        .and_then(|attempt| {
            attempt
                .tool_calls()
                .iter()
                .find(|call| call.tool_call_id() == tool_call_id)
        })
        .cloned()
}

fn finish_rewind_turn(
    journal: &mut SqliteRuntimeJournal,
    session_id: &SessionId,
    completed: bool,
) -> Result<(), RewindError> {
    let Some(turn) = journal.projection().current_turn() else {
        return Err(RewindError::InvalidBranchState);
    };
    if turn.terminal().is_some() {
        return Ok(());
    }
    let attempt = journal
        .projection()
        .current_attempt()
        .cloned()
        .ok_or(RewindError::InvalidBranchState)?;
    if !attempt.transport_ended() {
        commit_action(
            journal,
            rewind_named_id(session_id.as_str(), "transport-end-command", CommandId::new),
            ReducerAction::RecordProviderTransportEnded {
                attempt_id: attempt.id().clone(),
            },
            Vec::new(),
        )?;
    }
    if attempt.outcome().is_none() {
        commit_action(
            journal,
            rewind_named_id(
                session_id.as_str(),
                "attempt-terminal-command",
                CommandId::new,
            ),
            ReducerAction::RecordModelAttemptTerminal {
                attempt_id: attempt.id().clone(),
                outcome: if completed {
                    codepursuit_core::ModelAttemptOutcome::Completed
                } else {
                    codepursuit_core::ModelAttemptOutcome::Failed
                },
            },
            Vec::new(),
        )?;
    }
    if journal
        .projection()
        .current_turn()
        .is_some_and(|turn| turn.lifecycle() == TurnLifecycle::Active)
    {
        commit_action(
            journal,
            rewind_named_id(
                session_id.as_str(),
                "interrupt-request-command",
                CommandId::new,
            ),
            ReducerAction::RequestTurnInterrupt,
            Vec::new(),
        )?;
    }
    if journal
        .projection()
        .current_turn()
        .is_some_and(|turn| turn.lifecycle() == TurnLifecycle::Interrupting)
    {
        commit_action(
            journal,
            rewind_named_id(session_id.as_str(), "interrupt-command", CommandId::new),
            ReducerAction::InterruptTurn,
            Vec::new(),
        )?;
    }
    Ok(())
}

fn managed_commands(session_id: &SessionId, index: usize) -> ManagedWriteCommandIds {
    ManagedWriteCommandIds::new(
        rewind_id(
            session_id.as_str(),
            "effect-start-command",
            index,
            CommandId::new,
        ),
        rewind_id(
            session_id.as_str(),
            "mutation-applied-command",
            index,
            CommandId::new,
        ),
        rewind_id(
            session_id.as_str(),
            "mutation-finalized-command",
            index,
            CommandId::new,
        ),
        rewind_id(
            session_id.as_str(),
            "mutation-settlement-command",
            index,
            CommandId::new,
        ),
        rewind_id(
            session_id.as_str(),
            "effect-outcome-command",
            index,
            CommandId::new,
        ),
        rewind_id(
            session_id.as_str(),
            "tool-outcome-command",
            index,
            CommandId::new,
        ),
        rewind_id(
            session_id.as_str(),
            "turn-terminal-command",
            index,
            CommandId::new,
        ),
    )
}

fn commit_action(
    journal: &mut SqliteRuntimeJournal,
    command_id: CommandId,
    action: ReducerAction,
    ledger: Vec<SemanticLedgerEntry>,
) -> Result<JournalCommit, RewindError> {
    let expected_revision = journal.projection().revision();
    let reduction = reduce(
        journal.projection(),
        ReducerCommand {
            expected_revision,
            action,
        },
    )?;
    Ok(journal.commit(command_id, expected_revision, reduction, ledger)?)
}

fn rewind_named_id<T>(
    session: &str,
    kind: &str,
    constructor: impl FnOnce(String) -> Result<T, codepursuit_protocol::InvalidIdentifier>,
) -> T {
    constructor(format!("{session}:rewind:{kind}")).expect("derived rewind ID is non-empty")
}

/// Local rewind uses this internal attempt to record edits without calling a model.
pub fn rewind_attempt_id(session_id: &SessionId) -> ModelAttemptId {
    rewind_named_id(session_id.as_str(), "attempt", ModelAttemptId::new)
}

fn rewind_id<T>(
    session: &str,
    kind: &str,
    index: usize,
    constructor: impl FnOnce(String) -> Result<T, codepursuit_protocol::InvalidIdentifier>,
) -> T {
    constructor(format!("{session}:rewind:{kind}:{index}")).expect("derived rewind ID is non-empty")
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_protocol::{
        LocalShellOutcomeCommittedPayload, LocalShellScope, LocalShellStartedPayload,
    };

    fn ledger_for_effect(
        operation: &str,
        principal_kind: ToolPrincipalKind,
        principal_id: &str,
        egress_destinations: Vec<String>,
        outcome: EffectOutcome,
    ) -> Vec<SemanticLedgerEntry> {
        let turn_id = TurnId::new("rewind-limitation-turn").unwrap();
        let attempt_id = ModelAttemptId::new("rewind-limitation-attempt").unwrap();
        let tool_call_id = ToolCallId::new("rewind-limitation-call").unwrap();
        let effect_id = EffectId::new("rewind-limitation-effect").unwrap();
        let intent = ToolIntent::new(
            tool_call_id.clone(),
            ToolPrincipal::new(
                principal_kind,
                principal_id,
                codepursuit_protocol::WorkspaceId::new("rewind-workspace").unwrap(),
            )
            .unwrap(),
            operation,
            "{}",
            Vec::new(),
            egress_destinations,
            vec![PlannedEffect::new(
                effect_id.clone(),
                EffectRecovery::ManualRecovery,
            )],
        )
        .unwrap();
        vec![
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                tool_call_id: tool_call_id.clone(),
                proposal: ToolProposal::new(tool_call_id.clone(), operation, "{}").unwrap(),
                intent: intent.clone(),
            },
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id,
                attempt_id,
                tool_call_id,
                intent_digest: intent.digest().clone(),
                outcome: CanonicalToolOutcome::Effect(codepursuit_protocol::EffectToolOutcome {
                    effect_id,
                    outcome,
                    result: None,
                }),
            },
        ]
    }

    #[test]
    fn managed_operation_without_a_mutation_record_is_reported_as_unmanaged() {
        let ledger = ledger_for_effect(
            MANAGED_MUTATION_OPERATION_NAME_V1,
            ToolPrincipalKind::Builtin,
            LOCAL_REWIND_PRINCIPAL_ID,
            Vec::new(),
            EffectOutcome::Applied,
        );

        assert_eq!(
            ledger_limitations(&ledger, 0, &[]),
            vec![RewindLimitation::UnmanagedEffect {
                operation: MANAGED_MUTATION_OPERATION_NAME_V1.to_owned(),
            }]
        );
    }

    fn local_shell_ledger(outcome: Option<EffectOutcome>) -> Vec<SemanticLedgerEntry> {
        let turn_id = TurnId::new("rewind-local-shell-turn").unwrap();
        let mut ledger = vec![SemanticLedgerEntry::LocalShellStarted {
            shell: LocalShellStartedPayload {
                turn_id: turn_id.clone(),
                command: "printf marker".to_owned(),
                scope: LocalShellScope::Workspace,
            },
        }];
        if let Some(outcome) = outcome {
            ledger.push(SemanticLedgerEntry::LocalShellOutcomeCommitted {
                shell: LocalShellOutcomeCommittedPayload {
                    turn_id,
                    outcome,
                    result: None,
                },
            });
        }
        ledger
    }

    #[test]
    fn shell_turns_after_the_frontier_are_unmanaged_even_when_the_process_failed() {
        let limitation = RewindLimitation::UnmanagedEffect {
            operation: "local shell command".to_owned(),
        };
        for outcome in [
            EffectOutcome::Applied,
            EffectOutcome::Failed,
            EffectOutcome::Cancelled,
            EffectOutcome::TimedOut,
        ] {
            let ledger = local_shell_ledger(Some(outcome));
            assert_eq!(
                ledger_limitations(&ledger, 0, &[]),
                vec![limitation.clone()]
            );
            assert!(ledger_limitations(&ledger, ledger.len(), &[]).is_empty());
        }
        for ledger in [
            local_shell_ledger(None),
            local_shell_ledger(Some(EffectOutcome::OutcomeUnknown)),
        ] {
            assert_eq!(
                ledger_limitations(&ledger, 0, &[]),
                vec![RewindLimitation::OutcomeUnknown {
                    operation: "local shell command".to_owned(),
                }]
            );
        }
    }

    #[test]
    fn process_run_failures_cancellations_and_timeouts_can_leave_unmanaged_effects() {
        for outcome in [
            EffectOutcome::Failed,
            EffectOutcome::Cancelled,
            EffectOutcome::TimedOut,
        ] {
            let ledger = ledger_for_effect(
                crate::tools::PROCESS_RUN_OPERATION,
                ToolPrincipalKind::Builtin,
                codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1,
                Vec::new(),
                outcome,
            );
            assert_eq!(
                ledger_limitations(&ledger, 0, &[]),
                vec![RewindLimitation::UnmanagedEffect {
                    operation: crate::tools::PROCESS_RUN_OPERATION.to_owned(),
                }]
            );
        }
    }

    #[test]
    fn applied_builtin_read_queries_are_not_rewind_limitations() {
        for operation in [
            crate::tools::WORKSPACE_READ_OPERATION,
            crate::tools::WORKSPACE_LIST_OPERATION,
            crate::tools::WORKSPACE_GLOB_OPERATION,
            crate::tools::WORKSPACE_SEARCH_OPERATION,
            crate::tools::GIT_STATUS_OPERATION,
            crate::tools::GIT_DIFF_OPERATION,
            crate::tools::GIT_READ_FILE_OPERATION,
            crate::tools::GIT_GLOB_OPERATION,
        ] {
            let ledger = ledger_for_effect(
                operation,
                ToolPrincipalKind::Builtin,
                codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1,
                Vec::new(),
                EffectOutcome::Applied,
            );
            assert!(
                ledger_limitations(&ledger, 0, &[]).is_empty(),
                "{operation}"
            );
        }

        let verification = ledger_for_effect(
            crate::tools::VERIFICATION_RUN_OPERATION,
            ToolPrincipalKind::Builtin,
            codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1,
            Vec::new(),
            EffectOutcome::Applied,
        );
        assert_eq!(
            ledger_limitations(&verification, 0, &[]),
            vec![RewindLimitation::UnmanagedEffect {
                operation: crate::tools::VERIFICATION_RUN_OPERATION.to_owned(),
            }]
        );

        let non_builtin_read = ledger_for_effect(
            crate::tools::WORKSPACE_READ_OPERATION,
            ToolPrincipalKind::Mcp,
            "mcp.reader",
            Vec::new(),
            EffectOutcome::Applied,
        );
        assert_eq!(
            ledger_limitations(&non_builtin_read, 0, &[]),
            vec![RewindLimitation::UnmanagedEffect {
                operation: crate::tools::WORKSPACE_READ_OPERATION.to_owned(),
            }]
        );

        let unknown_read = ledger_for_effect(
            crate::tools::WORKSPACE_READ_OPERATION,
            ToolPrincipalKind::Builtin,
            codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1,
            Vec::new(),
            EffectOutcome::OutcomeUnknown,
        );
        assert_eq!(
            ledger_limitations(&unknown_read, 0, &[]),
            vec![RewindLimitation::OutcomeUnknown {
                operation: crate::tools::WORKSPACE_READ_OPERATION.to_owned(),
            }]
        );

        let external_read = ledger_for_effect(
            crate::tools::WORKSPACE_READ_OPERATION,
            ToolPrincipalKind::Builtin,
            codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1,
            vec!["https://example.invalid".to_owned()],
            EffectOutcome::Applied,
        );
        assert_eq!(
            ledger_limitations(&external_read, 0, &[]),
            vec![RewindLimitation::ExternalEffect {
                operation: crate::tools::WORKSPACE_READ_OPERATION.to_owned(),
            }]
        );
    }
}
