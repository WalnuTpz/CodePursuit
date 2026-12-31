use super::*;
use rusqlite::backup::{Backup, StepResult};
use std::collections::{BTreeMap, HashMap};

/// Counts validated durable content in one native database backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DatabaseBackupSummary {
    pub sessions: usize,
    pub blobs: usize,
    pub pending_mutations: usize,
}

#[derive(Default)]
pub(crate) struct BlobReferences {
    pub(crate) by_digest: BTreeMap<codepursuit_core::Sha256Digest, CasBlobReferenceV1>,
    pub(crate) catalog_required: std::collections::HashSet<codepursuit_core::Sha256Digest>,
}

impl BlobReferences {
    pub(crate) fn add(
        &mut self,
        reference: CasBlobReferenceV1,
        require_catalog_row: bool,
    ) -> Result<(), SqliteJournalError> {
        let digest = reference.digest().clone();
        if let Some(existing) = self.by_digest.get(&digest) {
            if existing.size_bytes() != reference.size_bytes() {
                return Err(corrupt(format!(
                    "CAS digest {} is referenced with conflicting sizes",
                    digest.to_lower_hex()
                )));
            }
        } else {
            self.by_digest.insert(digest.clone(), reference);
        }
        if require_catalog_row {
            self.catalog_required.insert(digest);
        }
        Ok(())
    }
}

pub(crate) struct PersistedSessionBlobReferences {
    pub(crate) session_id: SessionId,
    pub(crate) references: BlobReferences,
    material_ranges: BTreeMap<Sha256Digest, Vec<InputAttachmentSelection>>,
    pub(crate) projection: SessionState,
    pub(crate) records: Vec<ExecutionTransaction>,
}

pub(crate) struct PersistedBlobReferences {
    pub(crate) sessions: Vec<PersistedSessionBlobReferences>,
    pub(crate) pending_mutations: usize,
}

type OutputKey = (String, String, String);

struct StoredToolOutput {
    digest_algorithm: String,
    digest: String,
    size_bytes: u64,
    head_bytes: u64,
    unavailable_bytes: u64,
    media_type: String,
    sensitivity: String,
    recorded_event_sequence: u64,
}

/// Create a consistent SQLite image at an absent destination using SQLite's
/// backup API. The caller owns the surrounding data-group and owner-lock
/// boundaries; this function does not modify the source database.
pub fn backup_database(source: &Path, destination: &Path) -> Result<(), SqliteJournalError> {
    backup_from(&open_backup_source(source)?, destination)
}

impl SqliteRuntimeJournal {
    /// Check each Session's launch settings before copying the same read snapshot.
    /// The caller holds the database owner lock, as for `backup_database`.
    pub fn backup_with_session_bindings(
        source: &Path,
        destination: &Path,
        mut visit: impl FnMut(&SessionId, Option<&SessionDescriptor>, &[WorkspaceRootBindingV1]),
    ) -> Result<(), SqliteJournalError> {
        let connection = open_backup_source(source)?;
        let snapshot = connection.unchecked_transaction().map_err(map_sqlite)?;
        for id in backup_session_ids(&snapshot)? {
            let header = load_session_header(&snapshot, &id)?;
            let roots = load_workspace_bindings(&snapshot, &id)?;
            visit(&id, header.descriptor.as_ref(), &roots);
        }
        backup_from(&snapshot, destination)
    }
}

fn open_backup_source(source: &Path) -> Result<Connection, SqliteJournalError> {
    if !source.exists() {
        return Err(SqliteJournalError::DatabaseNotFound {
            path: source.to_path_buf(),
        });
    }

    let source_connection = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(map_sqlite)?;
    source_connection
        .busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))
        .map_err(map_sqlite)?;
    validate_database_contract(&source_connection)?;
    Ok(source_connection)
}

fn backup_from(source: &Connection, destination: &Path) -> Result<(), SqliteJournalError> {
    let (created_file, target) = create_database_file(destination)?;
    backup_into_created_file(source, target)
        .and_then(|()| require_absent_sidecars(destination))
        .and_then(|()| created_file.sync_all().map_err(map_io))
        .map_err(|error| cleanup_failed_database(destination, &created_file, false, error))
}

fn backup_into_created_file(
    source: &Connection,
    mut target: Connection,
) -> Result<(), SqliteJournalError> {
    target
        .busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))
        .map_err(map_sqlite)?;

    {
        let backup = Backup::new(source, &mut target).map_err(map_sqlite)?;
        loop {
            match backup.step(-1).map_err(map_sqlite)? {
                StepResult::Done => break,
                StepResult::More => continue,
                StepResult::Busy | StepResult::Locked => {
                    return Err(SqliteJournalError::Busy {
                        detail: "SQLite backup could not acquire a source or destination lock"
                            .to_owned(),
                    });
                }
                result => {
                    return Err(SqliteJournalError::Sqlite {
                        detail: format!("SQLite backup returned an unsupported state: {result:?}"),
                    });
                }
            }
        }
    }

    // Keep the standalone image free of SQLite sidecars. Reopening the
    // normal journal applies CodePursuit's WAL settings when it is used again.
    let journal_mode: String = target
        .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
        .map_err(map_sqlite)?;
    if !journal_mode.eq_ignore_ascii_case("delete") {
        return Err(SqliteJournalError::Sqlite {
            detail: format!("SQLite backup destination remained in {journal_mode} mode"),
        });
    }
    Ok(())
}

/// Explicitly validate a database image and its bound CAS references.
///
/// This is a full-history operation intended for backup and restore. It checks
/// the current schema, foreign keys, every Session's existing replay contract,
/// the database/CAS binding, and every persisted CAS reference. Blob bytes are
/// read once per digest while each reference's own metadata is checked.
pub fn validate_database_backup(
    database: &Path,
    cas_root: &Path,
) -> Result<DatabaseBackupSummary, SqliteJournalError> {
    if !database.exists() {
        return Err(SqliteJournalError::DatabaseNotFound {
            path: database.to_path_buf(),
        });
    }
    let mut connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(map_sqlite)?;
    connection
        .busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))
        .map_err(map_sqlite)?;

    let snapshot = connection
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(map_sqlite)?;
    validate_database_contract(&snapshot)?;
    validate_foreign_keys(&snapshot)?;
    super::coding_tasks::validate_all_coding_facts(&snapshot)?;
    super::delete::validate_pending_delete(&snapshot)?;

    let persisted = collect_persisted_blob_references(&snapshot)?;
    let mut references = BlobReferences::default();
    let mut material_ranges = BTreeMap::<Sha256Digest, Vec<InputAttachmentSelection>>::new();
    for session in &persisted.sessions {
        for (digest, reference) in &session.references.by_digest {
            references.add(
                reference.clone(),
                session.references.catalog_required.contains(digest),
            )?;
        }
        for (digest, selections) in &session.material_ranges {
            material_ranges
                .entry(digest.clone())
                .or_default()
                .extend(selections.iter().cloned());
        }
    }
    let session_count = persisted.sessions.len();

    let catalog = load_cas_blob_metadata(&snapshot)?;
    for (digest, reference) in &references.by_digest {
        let reference_size = reference.size_bytes();
        if let Some(catalog_size) = catalog.get(digest)
            && *catalog_size != reference_size
        {
            return Err(corrupt(format!(
                "CAS metadata size for {} does not match its persisted reference",
                digest.to_lower_hex()
            )));
        }
        if references.catalog_required.contains(digest) && !catalog.contains_key(digest) {
            return Err(corrupt(format!(
                "CAS metadata for referenced blob {} is missing",
                digest.to_lower_hex()
            )));
        }
    }

    let binding = snapshot
        .query_row(
            "SELECT store_id FROM cas_store_binding WHERE singleton = 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    let store = match binding {
        Some(_) => Some(open_bound_cas_store(&snapshot, cas_root)?),
        None if references.by_digest.is_empty() && catalog.is_empty() => None,
        None => return Err(SqliteJournalError::CasStoreIdentityMismatch),
    };
    if let Some(store) = store.as_ref() {
        for (digest, reference) in &references.by_digest {
            let bytes =
                store
                    .read_reference(reference)
                    .map_err(|error| SqliteJournalError::Cas {
                        detail: format!(
                            "referenced CAS blob {} is unavailable or corrupt: {error}",
                            digest.to_lower_hex()
                        ),
                    })?;
            if let Some(selections) = material_ranges.get(digest) {
                validate_material_bytes(&bytes, selections)?;
            }
            // Every reference was checked above for valid metadata and common
            // size. The single content read verifies the digest for all of them.
        }
        store.revalidate_namespace()?;
    }

    snapshot.commit().map_err(map_sqlite)?;
    Ok(DatabaseBackupSummary {
        sessions: session_count,
        blobs: references.by_digest.len(),
        pending_mutations: persisted.pending_mutations,
    })
}

fn backup_session_ids(connection: &Connection) -> Result<Vec<SessionId>, SqliteJournalError> {
    let mut statement = connection
        .prepare("SELECT session_id FROM runtime_sessions ORDER BY session_id")
        .map_err(map_sqlite)?;
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(map_sqlite)?
        .map(|row| {
            SessionId::new(row.map_err(map_sqlite)?).map_err(|error| corrupt(error.to_string()))
        })
        .collect()
}

/// Collect every durable CAS reference, partitioned by Session. This is an
/// explicit maintenance operation: it replays the persisted Session history
/// and parses attachment/reference metadata, but does not read CAS object
/// bodies. The caller is responsible for validating the database contract,
/// foreign keys, and holding the database owner lock where required.
pub(crate) fn collect_persisted_blob_references(
    connection: &Connection,
) -> Result<PersistedBlobReferences, SqliteJournalError> {
    let session_ids = backup_session_ids(connection)?;
    let mut sessions = Vec::with_capacity(session_ids.len());
    let mut pending_mutations = 0usize;
    for session_id in session_ids {
        let header = load_session_header(connection, &session_id)?;
        load_workspace_bindings(connection, &session_id)?;
        let initial = SessionState::new_with_context(
            session_id.clone(),
            header.initial_context_epoch,
            header.initial_compacted_ledger_entries,
        );
        let loaded = load_database_state(connection, &initial)?;

        let mut references = BlobReferences::default();
        let mut material_ranges = BTreeMap::new();
        for (digest, (reference, selections)) in material_references(connection, &session_id)? {
            references.add(reference, false)?;
            material_ranges.insert(digest, selections);
        }
        for selection in load_durable_input_selections(connection, &session_id)? {
            if let Some((blob, origin)) = selection.fixed_image_source() {
                references.add(blob.clone(), false)?;
                references.add(origin.original_blob.clone(), false)?;
            }
        }
        for mutation in loaded.projection.managed_mutations() {
            let status = loaded
                .projection
                .managed_mutation_status(mutation.mutation_id())
                .ok_or_else(|| corrupt("managed mutation status is missing from replay"))?;
            if matches!(
                status,
                codepursuit_core::ManagedMutationStatus::Prepared
                    | codepursuit_core::ManagedMutationStatus::Applied
                    | codepursuit_core::ManagedMutationStatus::RecoveryRequired
            ) {
                pending_mutations = pending_mutations.saturating_add(1);
            }
            for (_, reference) in mutation_references(mutation) {
                references.add(reference.clone(), true)?;
            }
        }

        for entry in &loaded.effective_ledger.entries {
            match entry {
                SemanticLedgerEntry::UserInputAccepted { attachments, .. } => {
                    for blob in attachments.iter().flat_map(attachment_blob_references) {
                        references.add(blob.clone(), false)?;
                    }
                }
                SemanticLedgerEntry::CanonicalToolOutcomeCommitted { outcome, .. } => {
                    add_tool_outcome_references(outcome, &mut references)?;
                }
                _ => {}
            }
        }

        let mut queue_statement = connection
            .prepare(
                "SELECT attachments_json FROM follow_up_queue
                 WHERE session_id = ?1 ORDER BY ordinal",
            )
            .map_err(map_sqlite)?;
        let queue_rows = queue_statement
            .query_map([session_id.as_str()], |row| row.get::<_, String>(0))
            .map_err(map_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite)?;
        for attachments_json in queue_rows {
            let (_, captured) = decode_follow_up_queue_attachments(&attachments_json)?;
            for blob in captured.iter().flat_map(attachment_blob_references) {
                references.add(blob.clone(), false)?;
            }
        }
        for row in load_recovered_rows(connection, &session_id)? {
            for blob in row
                .canonical
                .captured_attachments
                .iter()
                .flat_map(attachment_blob_references)
            {
                references.add(blob.clone(), false)?;
            }
            if let Some(submission) = row.submission {
                for blob in submission
                    .captured_attachments
                    .iter()
                    .flat_map(attachment_blob_references)
                {
                    references.add(blob.clone(), false)?;
                }
            }
        }

        for transaction in &loaded.records {
            for event_record in transaction.events() {
                if let codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded {
                    result: Some(result),
                    ..
                } = event_record.event()
                {
                    for image in result.image_references() {
                        references
                            .add(tool_image_cas_reference(image, result.sensitivity())?, true)?;
                    }
                }
            }
        }
        validate_retained_outputs(connection, &session_id, &loaded.records, &mut references)?;
        validate_retained_web_sources(connection, &session_id, &loaded.records, &mut references)?;
        validate_retained_mcp_results(connection, &session_id, &loaded.records, &mut references)?;
        collect_background_process_output_references(connection, &session_id, &mut references)?;
        sessions.push(PersistedSessionBlobReferences {
            session_id,
            references,
            material_ranges,
            projection: loaded.projection,
            records: loaded.records,
        });
    }
    Ok(PersistedBlobReferences {
        sessions,
        pending_mutations,
    })
}

fn collect_background_process_output_references(
    connection: &Connection,
    session_id: &SessionId,
    references: &mut BlobReferences,
) -> Result<(), SqliteJournalError> {
    let mut statement = connection
        .prepare(
            "SELECT digest_algorithm, digest, size_bytes, media_type, sensitivity
             FROM background_process_task_output WHERE session_id = ?1",
        )
        .map_err(map_sqlite)?;
    let rows = statement
        .query_map([session_id.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(map_sqlite)?;
    for row in rows {
        let (algorithm, raw_digest, size_bytes, media_type, sensitivity) =
            row.map_err(map_sqlite)?;
        if algorithm != crate::CAS_DIGEST_ALGORITHM_V1 {
            return Err(corrupt(format!(
                "unsupported background process output digest algorithm {algorithm:?}"
            )));
        }
        let digest = Sha256Digest::from_lower_hex(&raw_digest)
            .map_err(|_| corrupt("invalid background process output digest"))?;
        let sensitivity = match sensitivity.as_str() {
            "public" | "workspace" => codepursuit_core::CasSensitivity::Workspace,
            "sensitive" => codepursuit_core::CasSensitivity::Sensitive,
            other => {
                return Err(corrupt(format!(
                    "unknown background process output sensitivity {other:?}"
                )));
            }
        };
        let reference = CasBlobReferenceV1::new(
            digest,
            from_sqlite_u64(size_bytes, "background process output size")?,
            media_type,
            sensitivity,
        )
        .map_err(|error| corrupt(error.to_string()))?;
        references.add(reference, true)?;
    }
    Ok(())
}

fn add_tool_outcome_references(
    outcome: &codepursuit_protocol::CanonicalToolOutcome,
    references: &mut BlobReferences,
) -> Result<(), SqliteJournalError> {
    match outcome {
        codepursuit_protocol::CanonicalToolOutcome::Effect(effect) => {
            if let Some(result) = effect.result.as_ref() {
                add_tool_result_references(result, references)?;
            }
        }
        codepursuit_protocol::CanonicalToolOutcome::Effects(effects) => {
            for disposition in effects.effects() {
                if let codepursuit_protocol::EffectDisposition::Observed(effect) = disposition
                    && let Some(result) = effect.result.as_ref()
                {
                    add_tool_result_references(result, references)?;
                }
            }
        }
        codepursuit_protocol::CanonicalToolOutcome::NotExecuted(_) => {}
    }
    Ok(())
}

fn add_tool_result_references(
    result: &ToolResult,
    references: &mut BlobReferences,
) -> Result<(), SqliteJournalError> {
    for image in result.image_references() {
        references.add(tool_image_cas_reference(image, result.sensitivity())?, true)?;
    }
    if let Some(source) = result.web_source() {
        references.add(web_source::web_source_cas_reference(source)?, true)?;
    }
    if let Some(reference) = result.mcp_result() {
        references.add(
            mcp_result::mcp_result_cas_reference(reference, result.sensitivity())?,
            true,
        )?;
    }
    Ok(())
}

fn validate_retained_mcp_results(
    connection: &Connection,
    session_id: &SessionId,
    records: &[ExecutionTransaction],
    references: &mut BlobReferences,
) -> Result<(), SqliteJournalError> {
    let mut stored = HashMap::new();
    let mut statement = connection
        .prepare(
            "SELECT attempt_id, effect_id, digest_algorithm, digest, size_bytes,
                    source_json, sensitivity, recorded_event_sequence
             FROM mcp_result_artifacts WHERE session_id = ?1",
        )
        .map_err(map_sqlite)?;
    let rows = statement
        .query_map([session_id.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })
        .map_err(map_sqlite)?;
    for row in rows {
        let (attempt, effect, algorithm, digest, size, source_json, sensitivity, sequence) =
            row.map_err(map_sqlite)?;
        let source = serde_json::from_str(&source_json).map_err(|error| {
            SqliteJournalError::McpResultReferenceInvalid {
                detail: format!("invalid retained MCP result metadata: {error}"),
            }
        })?;
        let reference = codepursuit_protocol::McpResultReference {
            digest,
            size_bytes: from_sqlite_u64(size, "MCP result size")?,
            source,
        };
        let sequence = from_sqlite_u64(sequence, "MCP result event sequence")?;
        stored.insert(
            (attempt, effect),
            (algorithm, reference, sensitivity, sequence),
        );
    }

    for transaction in records {
        for event_record in transaction.events() {
            let codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded {
                attempt_id,
                effect_id,
                outcome,
                result: Some(result),
                ..
            } = event_record.event()
            else {
                continue;
            };
            let Some(reference) = result.mcp_result() else {
                continue;
            };
            let key = (
                attempt_id.as_str().to_owned(),
                effect_id.as_str().to_owned(),
            );
            let (algorithm, stored_reference, sensitivity, sequence) =
                stored.remove(&key).ok_or_else(|| {
                    corrupt(format!(
                        "retained MCP result for Session {} has no artifact row",
                        session_id.as_str()
                    ))
                })?;
            if !matches!(
                outcome,
                codepursuit_protocol::EffectOutcome::Applied
                    | codepursuit_protocol::EffectOutcome::Failed
            ) || algorithm != crate::CAS_DIGEST_ALGORITHM_V1
                || stored_reference != *reference
                || sensitivity != tool_result_sensitivity_as_str(result.sensitivity())
                || sequence != event_record.sequence().0
            {
                return Err(SqliteJournalError::McpResultReferenceInvalid {
                    detail: format!(
                        "retained MCP result metadata in Session {} does not match its event",
                        session_id.as_str()
                    ),
                });
            }
            references.add(
                mcp_result::mcp_result_cas_reference(reference, result.sensitivity())?,
                true,
            )?;
        }
    }
    if !stored.is_empty() {
        return Err(corrupt(format!(
            "Session {} has retained MCP result artifact rows with no event reference",
            session_id.as_str()
        )));
    }
    Ok(())
}

fn validate_retained_web_sources(
    connection: &Connection,
    session_id: &SessionId,
    records: &[ExecutionTransaction],
    references: &mut BlobReferences,
) -> Result<(), SqliteJournalError> {
    let mut stored = HashMap::new();
    let mut statement = connection
        .prepare(
            "SELECT attempt_id, effect_id, digest_algorithm, digest, size_bytes,
                    source_json, recorded_event_sequence
             FROM web_source_artifacts WHERE session_id = ?1",
        )
        .map_err(map_sqlite)?;
    let rows = statement
        .query_map([session_id.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })
        .map_err(map_sqlite)?;
    for row in rows {
        let (attempt, effect, algorithm, digest, size, source_json, sequence) =
            row.map_err(map_sqlite)?;
        let source = serde_json::from_str(&source_json).map_err(|error| {
            SqliteJournalError::WebSourceReferenceInvalid {
                detail: format!("invalid retained web source metadata: {error}"),
            }
        })?;
        let reference = codepursuit_protocol::WebSourceReference {
            digest,
            size_bytes: from_sqlite_u64(size, "web source size")?,
            source,
        };
        let sequence = from_sqlite_u64(sequence, "web source event sequence")?;
        stored.insert((attempt, effect), (algorithm, reference, sequence));
    }

    for transaction in records {
        for event_record in transaction.events() {
            let codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded {
                attempt_id,
                effect_id,
                outcome,
                result: Some(result),
                ..
            } = event_record.event()
            else {
                continue;
            };
            let Some(reference) = result.web_source() else {
                continue;
            };
            let key = (
                attempt_id.as_str().to_owned(),
                effect_id.as_str().to_owned(),
            );
            let (algorithm, stored_reference, sequence) = stored.remove(&key).ok_or_else(|| {
                corrupt(format!(
                    "retained web source for Session {} has no artifact row",
                    session_id.as_str()
                ))
            })?;
            if *outcome != codepursuit_protocol::EffectOutcome::Applied
                || algorithm != crate::CAS_DIGEST_ALGORITHM_V1
                || stored_reference != *reference
                || sequence != event_record.sequence().0
            {
                return Err(SqliteJournalError::WebSourceReferenceInvalid {
                    detail: format!(
                        "retained web source metadata in Session {} does not match its event",
                        session_id.as_str()
                    ),
                });
            }
            references.add(web_source::web_source_cas_reference(reference)?, true)?;
        }
    }
    if !stored.is_empty() {
        return Err(corrupt(format!(
            "Session {} has retained web source artifact rows with no event reference",
            session_id.as_str()
        )));
    }
    Ok(())
}

fn validate_retained_outputs(
    connection: &Connection,
    session_id: &SessionId,
    records: &[ExecutionTransaction],
    references: &mut BlobReferences,
) -> Result<(), SqliteJournalError> {
    let mut stored = HashMap::<OutputKey, StoredToolOutput>::new();
    let mut statement = connection
        .prepare(
            "SELECT attempt_id, effect_id, stream, digest_algorithm, digest, size_bytes,
                    head_bytes, unavailable_bytes, media_type, sensitivity,
                    recorded_event_sequence
             FROM tool_output_artifacts WHERE session_id = ?1",
        )
        .map_err(map_sqlite)?;
    let rows = statement
        .query_map([session_id.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, i64>(10)?,
            ))
        })
        .map_err(map_sqlite)?;
    for row in rows {
        let (
            attempt_id,
            effect_id,
            stream,
            digest_algorithm,
            digest,
            size_bytes,
            head_bytes,
            unavailable_bytes,
            media_type,
            sensitivity,
            recorded_event_sequence,
        ) = row.map_err(map_sqlite)?;
        let key = (attempt_id, effect_id, stream);
        let value = StoredToolOutput {
            digest_algorithm,
            digest,
            size_bytes: from_sqlite_u64(size_bytes, "retained output size")?,
            head_bytes: from_sqlite_u64(head_bytes, "retained output head size")?,
            unavailable_bytes: from_sqlite_u64(
                unavailable_bytes,
                "retained output unavailable size",
            )?,
            media_type,
            sensitivity,
            recorded_event_sequence: from_sqlite_u64(
                recorded_event_sequence,
                "retained output event sequence",
            )?,
        };
        let _ = stored.insert(key, value);
    }

    for transaction in records {
        for event_record in transaction.events() {
            let codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded {
                attempt_id,
                effect_id,
                result: Some(result),
                ..
            } = event_record.event()
            else {
                continue;
            };
            for output in result.output_references() {
                let key = (
                    attempt_id.as_str().to_owned(),
                    effect_id.as_str().to_owned(),
                    output.stream.as_str().to_owned(),
                );
                let row = stored.remove(&key).ok_or_else(|| {
                    corrupt(format!(
                        "retained output {} for Session {} has no artifact row",
                        output.stream.as_str(),
                        session_id.as_str()
                    ))
                })?;
                let expected_sensitivity = tool_result_sensitivity_as_str(result.sensitivity());
                let expected_sequence = event_record.sequence().0;
                if row.digest_algorithm != "sha256"
                    || row.digest != output.digest
                    || row.size_bytes != output.stored_bytes
                    || row.head_bytes != output.head_bytes
                    || row.unavailable_bytes != output.unavailable_bytes
                    || row.media_type != "text/plain"
                    || row.sensitivity != expected_sensitivity
                    || row.recorded_event_sequence != expected_sequence
                {
                    return Err(SqliteJournalError::ToolOutputReferenceInvalid {
                        detail: format!(
                            "retained output metadata for {} in Session {} does not match its event",
                            output.stream.as_str(),
                            session_id.as_str()
                        ),
                    });
                }
                references.add(
                    tool_output_cas_reference(output, result.sensitivity())?,
                    true,
                )?;
            }
        }
    }
    if !stored.is_empty() {
        return Err(corrupt(format!(
            "Session {} has retained output artifact rows with no event reference",
            session_id.as_str()
        )));
    }
    Ok(())
}

fn tool_output_cas_reference(
    reference: &ToolOutputReference,
    sensitivity: ToolResultSensitivity,
) -> Result<CasBlobReferenceV1, SqliteJournalError> {
    if reference.stored_bytes == 0
        || reference.stored_bytes
            > u64::try_from(MAX_TOOL_OUTPUT_ARTIFACT_BYTES).expect("maximum fits u64")
        || reference.head_bytes > reference.stored_bytes
    {
        return Err(SqliteJournalError::ToolOutputReferenceInvalid {
            detail: "retained output exceeds its bounded metadata contract".to_owned(),
        });
    }
    let digest = Sha256Digest::from_lower_hex(&reference.digest).map_err(|_| {
        SqliteJournalError::ToolOutputReferenceInvalid {
            detail: "retained output digest is not lowercase SHA-256".to_owned(),
        }
    })?;
    let sensitivity = match sensitivity {
        ToolResultSensitivity::Public | ToolResultSensitivity::Workspace => {
            CasSensitivity::Workspace
        }
        ToolResultSensitivity::Sensitive => CasSensitivity::Sensitive,
    };
    CasBlobReferenceV1::new(digest, reference.stored_bytes, "text/plain", sensitivity).map_err(
        |error| SqliteJournalError::ToolOutputReferenceInvalid {
            detail: error.to_string(),
        },
    )
}

pub(crate) fn load_cas_blob_metadata(
    connection: &Connection,
) -> Result<BTreeMap<codepursuit_core::Sha256Digest, u64>, SqliteJournalError> {
    let mut statement = connection
        .prepare("SELECT digest_algorithm, digest, size_bytes FROM cas_blobs")
        .map_err(map_sqlite)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(map_sqlite)?;
    let mut metadata = BTreeMap::new();
    for row in rows {
        let (algorithm, raw_digest, size_bytes) = row.map_err(map_sqlite)?;
        if algorithm != crate::CAS_DIGEST_ALGORITHM_V1 {
            return Err(corrupt(format!(
                "unsupported CAS metadata digest algorithm {algorithm:?}"
            )));
        }
        let digest = Sha256Digest::from_lower_hex(&raw_digest)
            .map_err(|_| corrupt("invalid CAS metadata digest"))?;
        let size_bytes = from_sqlite_u64(size_bytes, "CAS metadata size")?;
        if metadata.insert(digest, size_bytes).is_some() {
            return Err(corrupt("duplicate CAS metadata digest"));
        }
    }
    Ok(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_core::{
        InputAttachment, InputAttachmentPath, ReducerAction, ReducerCommand, SemanticLedgerEntry,
        TurnInputSource, reduce,
    };
    use codepursuit_protocol::{CommandId, SessionId, TurnId};
    use std::fs::remove_file;
    use tempfile::TempDir;

    fn session_id(value: &str) -> SessionId {
        SessionId::new(value.to_owned()).unwrap()
    }

    #[test]
    fn backup_captures_committed_wal_draft_and_unbound_database_validates() {
        let directory = TempDir::new().unwrap();
        let source = directory.path().join("session.db");
        let destination = directory.path().join("backup.db");
        let id = session_id("backup-wal-session");
        let mut journal = SqliteRuntimeJournal::create(&source, id.clone()).unwrap();
        journal
            .save_input_draft("draft committed in WAL".to_owned(), Vec::new())
            .unwrap();

        let wal = sqlite_sidecar_path(&source, "-wal");
        assert!(wal.metadata().unwrap().len() > 0);
        backup_database(&source, &destination).unwrap();

        let copied = SqliteRuntimeJournal::open_read_only(&destination, id).unwrap();
        assert_eq!(
            copied.input_draft().unwrap().unwrap().input,
            "draft committed in WAL"
        );
        let summary =
            validate_database_backup(&destination, &directory.path().join("absent-unbound.cas"))
                .unwrap();
        assert_eq!(
            summary,
            DatabaseBackupSummary {
                sessions: 1,
                blobs: 0,
                pending_mutations: 0,
            }
        );
        assert!(!directory.path().join("absent-unbound.cas").exists());
        drop(copied);
        drop(journal);
    }

    #[test]
    fn validates_accepted_attachment_bytes_even_when_the_object_is_missing() {
        let directory = TempDir::new().unwrap();
        let database = directory.path().join("session.db");
        let cas_root = directory.path().join("session.db.cas");
        let id = session_id("backup-attachment-session");
        let mut journal = SqliteRuntimeJournal::create(&database, id.clone()).unwrap();
        journal.bind_cas_root(&cas_root).unwrap();

        let blob_input = MutationBlobInput::new(
            b"accepted attachment".to_vec(),
            "text/plain",
            CasSensitivity::Workspace,
        )
        .unwrap();
        let store = open_bound_cas_store(&journal.connection, &cas_root).unwrap();
        let blob = store
            .publish(BlobRole::Attachment, &blob_input, &mut |_| {})
            .unwrap();
        let attachment =
            InputAttachment::new(InputAttachmentPath::new("notes.txt").unwrap(), blob.clone())
                .unwrap();

        let turn_id = TurnId::new("backup-attachment-turn".to_owned()).unwrap();
        let revision = journal.projection().revision();
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision: revision,
                action: ReducerAction::StartTurn {
                    turn_id: turn_id.clone(),
                },
            },
        )
        .unwrap();
        journal
            .commit(
                CommandId::new("backup-attachment-start".to_owned()).unwrap(),
                revision,
                reduction,
                vec![SemanticLedgerEntry::UserInputAccepted {
                    turn_id,
                    source: TurnInputSource::User,
                    input: "inspect the attachment".to_owned(),
                    attachments: vec![attachment],
                }],
            )
            .unwrap();

        assert_eq!(
            validate_database_backup(&database, &cas_root).unwrap(),
            DatabaseBackupSummary {
                sessions: 1,
                blobs: 1,
                pending_mutations: 0,
            }
        );
        remove_file(cas_root.join("objects").join(blob.digest().to_lower_hex())).unwrap();
        assert!(matches!(
            validate_database_backup(&database, &cas_root),
            Err(SqliteJournalError::Cas { .. })
        ));
    }
}
