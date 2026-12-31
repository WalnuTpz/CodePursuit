use super::*;
use crate::sqlite::research_result::{
    decode_research_event, open_research_database, query_attempt_effect,
};
use codepursuit_core::{
    BUILTIN_TOOL_PRINCIPAL_ID_V1, MANAGED_MUTATION_OPERATION_NAME_V1, MAX_MANAGED_BLOB_BYTES,
    ManagedMutationOperation, ReducerEvent, ToolIntent, ToolPrincipalKind, WorkspaceRelativePathV1,
};
use codepursuit_protocol::{EffectOutcome, WorkspaceId};

/// One confirmed adoption. The caller verifies the reconstructed child against source_version.
pub struct CodingIntegrationPoint {
    pub task: BackgroundCodingTask,
    pub source_version: String,
    /// The published parent file, or None for a confirmed deletion.
    pub proposed: Option<Vec<u8>>,
    /// Original JSON from coding-merged:v1, interpreted by the merge implementation.
    pub parent_edits: Option<String>,
}

// Keep every operation on either end of the path. Filtering to finalized
// integrations here could skip an intervening removal or an unfinished write.
const PATH_HISTORY_SQL: &str = "SELECT m.mutation_id, p.sequence, p.payload_json,
                                       f.sequence, f.payload_json
    FROM managed_mutations AS m
    LEFT JOIN execution_events AS p
      ON p.session_id = m.session_id AND p.command_id = m.prepared_command_id AND p.ordinal = 0
    LEFT JOIN managed_mutation_phases AS phase
      ON phase.session_id = m.session_id AND phase.mutation_id = m.mutation_id
     AND phase.ordinal = 3 AND phase.phase = 'finalized'
    LEFT JOIN execution_events AS f
      ON f.session_id = m.session_id AND f.event_id = phase.event_id
    WHERE m.session_id = ?1 AND m.workspace_id = ?2
      AND (m.relative_target = ?3 OR m.move_destination = ?3)
    ORDER BY p.sequence DESC NULLS FIRST";

fn unavailable(detail: &str) -> SqliteJournalError {
    SqliteJournalError::CodingInvocationUnavailable {
        detail: detail.to_owned(),
    }
}

struct Source<'a> {
    task: &'a str,
    version: &'a str,
    base: &'a str,
    parent_edits: Option<&'a str>,
}

fn integration_source(intent: &ToolIntent) -> Result<Option<Source<'_>>, SqliteJournalError> {
    let mut task = None;
    let mut version = None;
    let mut base = None;
    let mut parent_edits = None;
    for resource in intent.resources() {
        match resource.split_once(':') {
            Some(("coding-task", id)) if task.is_none() => task = Some(id),
            Some(("coding-source", value)) if version.is_none() => version = Some(value),
            Some(("coding-base", commit)) if base.is_none() => base = Some(commit),
            Some(("coding-merged", value)) if parent_edits.is_none() => {
                parent_edits =
                    Some(value.strip_prefix("v1:").ok_or_else(|| {
                        unavailable("unsupported coding integration edit resource")
                    })?);
            }
            Some(("coding-task" | "coding-source" | "coding-base" | "coding-merged", _)) => {
                return Err(unavailable("ambiguous coding integration resources"));
            }
            _ => {}
        }
    }
    match (task, version, base) {
        (None, None, None) if parent_edits.is_none() => Ok(None),
        (Some(task), Some(version), Some(base))
            if version
                .strip_prefix("sha256:")
                .is_some_and(|hex| Sha256Digest::from_lower_hex(hex).is_ok()) =>
        {
            Ok(Some(Source {
                task,
                version,
                base,
                parent_edits,
            }))
        }
        _ => Err(unavailable("missing or invalid coding integration source")),
    }
}

impl ToolOutputStore {
    /// Return the latest adoption and only the predecessors needed to recover
    /// its child text, oldest first. An ordinary parent edit preserves lineage.
    /// A boundary may leave only merged points. Verify every source_version
    /// before using reconstructed child text, including the oldest point.
    pub fn read_coding_integration_history(
        &self,
        workspace_id: &WorkspaceId,
        path: &WorkspaceRelativePathV1,
        child_session_id: &str,
    ) -> Result<Vec<CodingIntegrationPoint>, SqliteJournalError> {
        let mut connection = open_research_database(&self.database_path)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(map_sqlite)?;
        validate_database_header(&tx)?;
        let store = open_bound_cas_store(&tx, &self.root_path)?;
        if store.store_id() != self.store_id || database_storage_identity(&tx)? != self.database_id
        {
            return Err(SqliteJournalError::CasStoreIdentityMismatch);
        }
        let points = read_points(
            &tx,
            &store,
            &self.session_id,
            workspace_id,
            path,
            child_session_id,
        )?;
        store.revalidate_namespace()?;
        tx.commit().map_err(map_sqlite)?;
        Ok(points)
    }
}

fn read_points(
    tx: &Transaction<'_>,
    store: &CasStore,
    session: &SessionId,
    workspace: &WorkspaceId,
    path: &WorkspaceRelativePathV1,
    child: &str,
) -> Result<Vec<CodingIntegrationPoint>, SqliteJournalError> {
    // The task foreign key binds this parent and child to one root.
    let root = match load_coding_root(tx, session.as_str(), child) {
        Ok(root) => root,
        Err(SqliteJournalError::BackgroundCodingTaskNotFound { .. }) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if root.lifetime != BackgroundCodingRootLifetime::Retained
        || root.setup_phase != BackgroundCodingSetupPhase::ChildBound
    {
        return Ok(Vec::new());
    }
    let mut statement = tx.prepare(PATH_HISTORY_SQL).map_err(map_sqlite)?;
    let mut rows = statement
        .query(params![session.as_str(), workspace.as_str(), path.as_str()])
        .map_err(map_sqlite)?;
    let mut points = Vec::new();
    let mut parent_removed = false;
    // Bound the retained file contents and verbatim edit coordinates together.
    let mut remaining = 2 * MAX_MANAGED_BLOB_BYTES;
    while let Some(row) = rows.next().map_err(map_sqlite)? {
        let Some((record, intent)) = confirmed_write(tx, row, session, workspace, path)? else {
            break;
        };
        let Some(source) = integration_source(&intent)? else {
            // A parent deletion must not turn an earlier adoption into a new
            // file candidate. Look back only to distinguish it from a free path.
            parent_removed |= matches!(
                record.operation(),
                ManagedMutationOperation::Delete | ManagedMutationOperation::Move
            );
            continue;
        };
        if intent.principal().kind() != ToolPrincipalKind::Builtin
            || intent.principal().id() != BUILTIN_TOOL_PRINCIPAL_ID_V1
            || intent.principal().workspace_id() != workspace
        {
            return Err(unavailable(
                "coding integration belongs to another principal",
            ));
        }
        let task = load_coding_task(tx, session.as_str(), source.task)?;
        if task.spec.child_session_id != child
            || root.spec.base_commit != source.base
            || !task.state.is_terminal()
            || task.state == BackgroundCodingTaskState::OutcomeUnknown
            || task.observed_end_sequence.is_none()
        {
            break;
        }
        if parent_removed {
            return Err(unavailable(
                "The parent removed or moved a previously integrated file. Review that change before recreating it.",
            ));
        }
        if record.operation() == ManagedMutationOperation::Delete && source.parent_edits.is_some() {
            return Err(unavailable(
                "coding integration deletion contains parent edits",
            ));
        }
        let proposed = record.proposed();
        if proposed.is_some_and(|reference| reference.sensitivity() == CasSensitivity::Sensitive) {
            return Err(SqliteJournalError::ToolOutputSensitive);
        }
        remaining = remaining
            .checked_sub(proposed.map_or(0, CasBlobReferenceV1::size_bytes))
            .and_then(|bytes| {
                bytes.checked_sub(source.parent_edits.map_or(0, |json| json.len() as u64))
            })
            .ok_or_else(|| unavailable("coding integration history exceeds the byte limit"))?;
        points.push(CodingIntegrationPoint {
            task,
            source_version: source.version.to_owned(),
            proposed: proposed
                .map(|reference| store.read_reference(reference))
                .transpose()?,
            parent_edits: source.parent_edits.map(str::to_owned),
        });
        if source.parent_edits.is_none() || record.operation() == ManagedMutationOperation::Create {
            break;
        }
    }
    points.reverse();
    Ok(points)
}

fn confirmed_write(
    tx: &Transaction<'_>,
    row: &Row<'_>,
    session: &SessionId,
    workspace: &WorkspaceId,
    path: &WorkspaceRelativePathV1,
) -> Result<Option<(Box<ManagedMutationRecordV1>, ToolIntent)>, SqliteJournalError> {
    let Some(finalized) = row.get::<_, Option<i64>>(3).map_err(map_sqlite)? else {
        return Ok(None);
    };
    let prepared: i64 = row.get(1).map_err(map_sqlite)?;
    let ReducerEvent::WorkspaceMutationPrepared { record } =
        decode_research_event(&row.get::<_, String>(2).map_err(map_sqlite)?)?
    else {
        return Err(corrupt("missing coding integration prepare record"));
    };
    let binding = record.tool_intent();
    let id: String = row.get(0).map_err(map_sqlite)?;
    let event = decode_research_event(&row.get::<_, String>(4).map_err(map_sqlite)?)?;
    if record.mutation_id().as_str() != id
        || binding.session_id() != session
        || record.workspace_id() != workspace
        || (record.relative_target() != path && record.move_destination() != Some(path))
        || !matches!(event, ReducerEvent::WorkspaceMutationFinalized { mutation_id } if &mutation_id == record.mutation_id())
    {
        return Err(corrupt("coding integration mutation identity mismatch"));
    }
    let matched = match query_attempt_effect(
        tx,
        session,
        binding.attempt_id(),
        binding.effect_id(),
        None,
        unavailable,
    ) {
        Ok(matched) => matched,
        // The file can be finalized before the effect outcome is durable.
        Err(SqliteJournalError::CodingInvocationUnavailable { .. }) => return Ok(None),
        Err(error) => return Err(error),
    };
    let intent = matched.intent;
    if !matched.committed || matched.observed.outcome != EffectOutcome::Applied {
        return Ok(None);
    }
    if !(matched.intent_sequence < prepared
        && prepared < finalized
        && finalized < matched.effect_sequence)
        || &matched.parent_turn_id != binding.turn_id()
        || intent.tool_call_id() != binding.tool_call_id()
        || intent.digest() != binding.intent_digest()
        || intent.normalized_operation() != MANAGED_MUTATION_OPERATION_NAME_V1
        || intent.normalized_arguments() != record.canonical_intent_arguments()
    {
        return Err(corrupt(
            "coding integration intent differs from the prepared mutation",
        ));
    }

    Ok(Some((record, intent)))
}
