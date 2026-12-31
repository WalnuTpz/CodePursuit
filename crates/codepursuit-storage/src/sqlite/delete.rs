use super::backup::{
    PersistedSessionBlobReferences, collect_persisted_blob_references, load_cas_blob_metadata,
};
use super::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Kind of external child Session database owned by a durable grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteChildKind {
    Research,
    Coding,
}

impl DeleteChildKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Research => "research",
            Self::Coding => "coding",
        }
    }

    pub(super) fn result_id(self, value: &serde_json::Value) -> Option<&str> {
        match self {
            Self::Research => value["session_id"].as_str(),
            Self::Coding => value["child_session_id"].as_str(),
        }
    }
}

/// A durable reference from one main-database Session to an external child.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteChildReference {
    pub parent_session_id: SessionId,
    pub kind: DeleteChildKind,
    pub child_session_id: SessionId,
}

/// Root metadata needed by the application to validate child grants while
/// enumerating immediate child database files. No input preview is loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteChildDatabaseInfo {
    pub database_id: String,
    pub cas_store_id: Option<String>,
    pub roots: Vec<DeleteChildDatabaseRoot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteChildDatabaseRoot {
    pub session_id: SessionId,
    pub revision: Revision,
    pub cursor: EventSequence,
    pub descriptor: Option<SessionDescriptor>,
}

/// A validated child database scope supplied by the application resolver.
/// `expected_scope` is opaque to callers; storage binds it into the deletion
/// token. `database_id`, `cas_store_id`, and `cas_candidates` let a later
/// retry clean only the child's saved CAS objects after the database is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteChildRef {
    pub parent_session_id: SessionId,
    pub kind: DeleteChildKind,
    pub id: SessionId,
    pub expected_scope: String,
    pub unresolved: Vec<DeleteUnresolvedSummary>,
    pub database_id: Option<String>,
    pub cas_store_id: Option<String>,
    pub cas_candidates: Vec<DeleteCasCandidate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteUnresolvedKind {
    ActiveTurn,
    RecoveryRequired,
    UnknownOutcome,
    UnsettledMutation,
    PendingGoalRequest,
    BackgroundResearch,
    BackgroundProcess,
    BackgroundCoding,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteUnresolvedSummary {
    pub kind: DeleteUnresolvedKind,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteCasCandidate {
    pub digest: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteSessionSummary {
    pub session_id: SessionId,
    pub revision: Revision,
    pub cursor: EventSequence,
    pub parent_session_id: Option<SessionId>,
    pub parent_checkpoint_id: Option<String>,
    pub record_count: u64,
    pub unresolved: Vec<DeleteUnresolvedSummary>,
}

/// Read-only main-database facts for one selected Session subtree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionDeleteScope {
    pub selected_sessions: Vec<DeleteSessionSummary>,
    pub selected_child_refs: Vec<DeleteChildReference>,
    pub surviving_child_refs: Vec<DeleteChildReference>,
    pub coding_roots: Vec<PendingCodingRootCandidate>,
    pub reclaimable_blobs: Vec<DeleteCasCandidate>,
    pub unresolved: Vec<DeleteUnresolvedSummary>,
    pub record_counts: BTreeMap<String, u64>,
    pub scope_token: String,
}

/// A main scope combined with exact child-database scope facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionDeletePreview {
    pub scope: SessionDeleteScope,
    pub children: Vec<DeleteChildRef>,
    pub scope_token: String,
    pub reclaimable_bytes: u64,
    pub unresolved: Vec<DeleteUnresolvedSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingChildCandidate {
    pub kind: DeleteChildKind,
    pub id: SessionId,
    #[serde(default)]
    pub expected_scope: String,
    pub database_id: Option<String>,
    pub cas_store_id: Option<String>,
    pub cas_candidates: Vec<DeleteCasCandidate>,
    pub coding_root: Option<PendingCodingRootCandidate>,
}

/// The original physical root facts remain durable until its cleanup is resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingCodingRootCandidate {
    pub parent_session_id: SessionId,
    pub root: BackgroundCodingRoot,
    pub has_unsettled_task: bool,
    pub retained_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingSessionDelete {
    pub operation_id: String,
    pub database_id: String,
    pub deleted_sessions: Vec<SessionId>,
    pub child_candidates: Vec<PendingChildCandidate>,
    pub coding_roots: Vec<PendingCodingRootCandidate>,
    pub cas_candidates: Vec<DeleteCasCandidate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionDeleteCleanupProgress {
    pub removed_blobs: u64,
    pub missing_blobs: u64,
    pub retained_blobs: u64,
    pub remaining_cas_candidates: u64,
    pub pending: bool,
}

impl SqliteRuntimeJournal {
    /// Build the exact logical deletion scope for a same-database descendant
    /// subtree. The caller must hold the Runtime database owner lock.
    pub fn delete_scope(
        database_path: impl AsRef<Path>,
        target: &SessionId,
    ) -> Result<SessionDeleteScope, SqliteJournalError> {
        let database_path = database_path.as_ref();
        let connection = open_read_only(database_path)?;
        let snapshot = connection.unchecked_transaction().map_err(map_sqlite)?;
        validate_database_contract(&snapshot)?;
        validate_foreign_keys(&snapshot)?;
        if pending_delete_exists(&snapshot)? {
            return Err(SqliteJournalError::SessionDeletePending);
        }
        let scope = compute_delete_scope(&snapshot, target)?;
        snapshot.commit().map_err(map_sqlite)?;
        Ok(scope)
    }

    /// Inspect a child database without reading its first-input previews.
    /// The application validates product-specific grants and file ownership.
    pub fn inspect_delete_child_database(
        database_path: impl AsRef<Path>,
    ) -> Result<DeleteChildDatabaseInfo, SqliteJournalError> {
        let database_path = database_path.as_ref();
        let connection = open_read_only(database_path)?;
        validate_database_contract(&connection)?;
        validate_foreign_keys(&connection)?;
        let database_id = database_storage_identity(&connection)?;
        let cas_store_id = cas_store_identity(&connection)?;
        let mut statement = connection
            .prepare(
                "SELECT sessions.session_id, projection.revision,
                        projection.last_event_sequence, sessions.descriptor_json
                 FROM runtime_sessions AS sessions
                 LEFT JOIN runtime_projection AS projection
                   ON projection.session_id = sessions.session_id
                 WHERE sessions.parent_session_id IS NULL
                 ORDER BY sessions.session_id",
            )
            .map_err(map_sqlite)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(map_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite)?;
        let mut roots = Vec::with_capacity(rows.len());
        for (raw_id, revision, cursor, descriptor_json) in rows {
            let session_id = SessionId::new(raw_id).map_err(|error| corrupt(error.to_string()))?;
            let (Some(revision), Some(cursor)) = (revision, cursor) else {
                return Err(corrupt(format!(
                    "child root Session {} has no projection",
                    session_id.as_str()
                )));
            };
            let descriptor = descriptor_json
                .as_deref()
                .map(decode_descriptor)
                .transpose()
                .map_err(|detail| SqliteJournalError::Codec { detail })?;
            roots.push(DeleteChildDatabaseRoot {
                session_id,
                revision: Revision(from_sqlite_u64(revision, "child root revision")?),
                cursor: EventSequence(from_sqlite_u64(cursor, "child root event cursor")?),
                descriptor,
            });
        }
        Ok(DeleteChildDatabaseInfo {
            database_id,
            cas_store_id,
            roots,
        })
    }

    /// Build a child-scope token after the application has validated its
    /// durable grant and acquired the child owner lock.
    pub fn delete_child_scope(
        database_path: impl AsRef<Path>,
        kind: DeleteChildKind,
        expected_child_id: &SessionId,
        expected_parent_id: &SessionId,
    ) -> Result<DeleteChildRef, SqliteJournalError> {
        let database_path = database_path.as_ref();
        validate_child_id(kind, expected_child_id)?;
        let connection = open_read_only(database_path)?;
        let snapshot = connection.unchecked_transaction().map_err(map_sqlite)?;
        validate_database_contract(&snapshot)?;
        validate_foreign_keys(&snapshot)?;
        if pending_delete_exists(&snapshot)? {
            return Err(SqliteJournalError::SessionDeletePending);
        }
        let root_parent = snapshot
            .query_row(
                "SELECT parent_session_id FROM runtime_sessions WHERE session_id = ?1",
                [expected_child_id.as_str()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(map_sqlite)?
            .ok_or_else(|| SqliteJournalError::SessionNotFound {
                session_id: expected_child_id.clone(),
            })?;
        if root_parent.is_some() {
            return Err(corrupt(
                "external child root unexpectedly has same-database lineage",
            ));
        }
        let scope = compute_delete_scope(&snapshot, expected_child_id)?;
        let database_id = database_storage_identity(&snapshot)?;
        let cas_store_id = cas_store_identity(&snapshot)?;
        // The combined preview also binds the CAS identity. Cleaning a separate
        // session can leave an initially unbound child with an empty CAS.
        let token_facts = ChildScopeTokenFacts {
            version: "skein-child-delete-scope-v1",
            kind,
            id: expected_child_id,
            parent_session_id: expected_parent_id,
            database_id: &database_id,
            scope_token: &scope.scope_token,
        };
        let expected_scope = fingerprint(&token_facts)?;
        snapshot.commit().map_err(map_sqlite)?;
        Ok(DeleteChildRef {
            parent_session_id: expected_parent_id.clone(),
            kind,
            id: expected_child_id.clone(),
            expected_scope,
            unresolved: scope.unresolved,
            database_id: Some(database_id),
            cas_store_id,
            cas_candidates: scope.reclaimable_blobs,
        })
    }

    /// Combine a main scope with all grant-validated child facts. The caller
    /// holds the main owner lock and each present child owner lock.
    pub fn preview_session_delete(
        scope: SessionDeleteScope,
        children: &[DeleteChildRef],
    ) -> Result<SessionDeletePreview, SqliteJournalError> {
        validate_child_ref_coverage(&scope, children)?;
        let exclusive_children = exclusive_child_ids(&scope, children);
        let mut unresolved = scope.unresolved.clone();
        for child in children
            .iter()
            .filter(|child| exclusive_children.contains(&(child.kind, child.id.clone())))
        {
            merge_unresolved(&mut unresolved, &child.unresolved);
        }
        let main_bytes = scope
            .reclaimable_blobs
            .iter()
            .try_fold(0_u64, |sum, blob| sum.checked_add(blob.size_bytes))
            .ok_or(SqliteJournalError::NumericOutOfRange {
                field: "session deletion reclaimable bytes",
            })?;
        let child_bytes = children
            .iter()
            .filter(|child| exclusive_children.contains(&(child.kind, child.id.clone())))
            .flat_map(|child| &child.cas_candidates)
            .try_fold(0_u64, |sum, blob| sum.checked_add(blob.size_bytes))
            .ok_or(SqliteJournalError::NumericOutOfRange {
                field: "child deletion reclaimable bytes",
            })?;
        let reclaimable_bytes =
            main_bytes
                .checked_add(child_bytes)
                .ok_or(SqliteJournalError::NumericOutOfRange {
                    field: "session deletion total reclaimable bytes",
                })?;
        let children = sorted_child_refs(children.to_vec());
        let scope_token = combined_scope_token(&scope.scope_token, &children)?;
        Ok(SessionDeletePreview {
            scope,
            children,
            scope_token,
            reclaimable_bytes,
            unresolved,
        })
    }

    /// Commit logical row deletion and one durable cleanup record. Filesystem
    /// cleanup is deliberately a separate, explicit retry operation.
    pub fn apply_session_delete(
        database_path: impl AsRef<Path>,
        target: &SessionId,
        children: &[DeleteChildRef],
        expected_scope: &str,
        discard_unresolved: bool,
    ) -> Result<PendingSessionDelete, SqliteJournalError> {
        let database_path = database_path.as_ref();
        let mut connection = open_read_write(database_path)?;
        configure_connection(&connection)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        validate_database_contract(&transaction)?;
        validate_foreign_keys(&transaction)?;
        if pending_delete_exists(&transaction)? {
            return Err(SqliteJournalError::SessionDeletePending);
        }
        let scope = compute_delete_scope(&transaction, target)?;
        validate_child_ref_coverage(&scope, children)?;
        let children = sorted_child_refs(children.to_vec());
        let scope_token = combined_scope_token(&scope.scope_token, &children)?;
        if scope_token != expected_scope {
            return Err(SqliteJournalError::SessionDeleteScopeStale);
        }
        let exclusive_children = exclusive_child_ids(&scope, &children);
        let mut unresolved = scope.unresolved.clone();
        for child in children
            .iter()
            .filter(|child| exclusive_children.contains(&(child.kind, child.id.clone())))
        {
            merge_unresolved(&mut unresolved, &child.unresolved);
        }
        let unresolved_count = unresolved.iter().map(|entry| entry.count).sum::<u64>();
        if unresolved_count > 0 && !discard_unresolved {
            return Err(SqliteJournalError::SessionDeleteHasUnresolvedWork {
                count: unresolved_count,
            });
        }
        transaction
            .execute_batch("PRAGMA defer_foreign_keys = ON")
            .map_err(map_sqlite)?;
        let database_id = database_storage_identity(&transaction)?;
        let operation_id = new_operation_id(&database_id, target, expected_scope);
        let deleted_sessions = scope
            .selected_sessions
            .iter()
            .map(|session| session.session_id.clone())
            .collect::<Vec<_>>();
        let child_candidates = children
            .iter()
            .filter(|child| exclusive_children.contains(&(child.kind, child.id.clone())))
            .map(|child| PendingChildCandidate {
                kind: child.kind,
                id: child.id.clone(),
                expected_scope: child.expected_scope.clone(),
                database_id: child.database_id.clone(),
                cas_store_id: child.cas_store_id.clone(),
                cas_candidates: child.cas_candidates.clone(),
                coding_root: if child.kind == DeleteChildKind::Coding {
                    scope
                        .coding_roots
                        .iter()
                        .find(|root| {
                            root.parent_session_id == child.parent_session_id
                                && root.root.spec.child_session_id == child.id.as_str()
                        })
                        .cloned()
                } else {
                    None
                },
            })
            .collect::<Vec<_>>();
        let cas_candidates = scope.reclaimable_blobs.clone();
        let coding_roots = scope.coding_roots.clone();
        delete_session_rows(&transaction, &deleted_sessions)?;
        remove_unreferenced_cas_catalog_rows(&transaction, &cas_candidates)?;
        transaction
            .execute(
                "INSERT INTO pending_session_delete(
                    singleton, operation_id, database_id, deleted_sessions_json,
                    child_candidates_json, coding_roots_json, cas_candidates_json
                 ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    operation_id,
                    database_id,
                    serde_json::to_string(&deleted_sessions).map_err(codec_error)?,
                    serde_json::to_string(&child_candidates).map_err(codec_error)?,
                    serde_json::to_string(&coding_roots).map_err(codec_error)?,
                    serde_json::to_string(&cas_candidates).map_err(codec_error)?,
                ],
            )
            .map_err(map_sqlite)?;
        let pending = PendingSessionDelete {
            operation_id: operation_id.clone(),
            database_id: database_storage_identity(&transaction)?,
            deleted_sessions,
            child_candidates,
            coding_roots,
            cas_candidates,
        };
        transaction.commit().map_err(|error| {
            SqliteJournalError::SessionDeleteCommitOutcomeUnknown {
                operation_id,
                detail: error.to_string(),
            }
        })?;
        Ok(pending)
    }

    /// Read the sole pending cleanup record. Ordinary Session open/read paths
    /// never inspect it.
    pub fn pending_session_delete(
        database_path: impl AsRef<Path>,
    ) -> Result<Option<PendingSessionDelete>, SqliteJournalError> {
        let connection = open_read_only(database_path.as_ref())?;
        validate_database_contract(&connection)?;
        load_pending_delete(&connection)
    }

    /// Retry only the saved main-CAS cleanup. New surviving references protect
    /// their objects and are removed from the pending candidate list.
    pub fn retry_session_delete_cas(
        database_path: impl AsRef<Path>,
        cas_root: impl AsRef<Path>,
        operation_id: &str,
    ) -> Result<SessionDeleteCleanupProgress, SqliteJournalError> {
        let database_path = database_path.as_ref();
        let cas_root = cas_root.as_ref();
        let mut connection = open_read_write(database_path)?;
        configure_connection(&connection)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        validate_database_contract(&transaction)?;
        let mut pending = load_pending_delete(&transaction)?
            .ok_or(SqliteJournalError::SessionDeleteOperationMismatch)?;
        if pending.operation_id != operation_id {
            return Err(SqliteJournalError::SessionDeleteOperationMismatch);
        }
        let surviving = collect_persisted_blob_references(&transaction)?;
        let mut live_sizes = HashMap::<String, u64>::new();
        for session in surviving.sessions {
            for (digest, reference) in session.references.by_digest {
                let digest = digest.to_lower_hex();
                let size = reference.size_bytes();
                if let Some(previous) = live_sizes.insert(digest.clone(), size)
                    && previous != size
                {
                    return Err(corrupt(format!(
                        "surviving CAS digest {digest} has conflicting sizes"
                    )));
                }
            }
        }
        let mut retained_blobs = 0_u64;
        pending.cas_candidates.retain(|candidate| {
            if live_sizes.contains_key(&candidate.digest) {
                retained_blobs += 1;
                false
            } else {
                true
            }
        });
        let database_id = database_storage_identity(&transaction)?;
        let store_id = cas_store_identity(&transaction)?;
        store_pending_delete(&transaction, &pending)?;
        transaction.commit().map_err(map_sqlite)?;

        let mut removed_blobs = 0_u64;
        let mut missing_blobs = 0_u64;
        let root_absent = match std::fs::symlink_metadata(cas_root) {
            Ok(_) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => {
                return Err(SqliteJournalError::Sqlite {
                    detail: error.to_string(),
                });
            }
        };
        if !pending.cas_candidates.is_empty() && root_absent {
            CasStore::sync_absent_root(cas_root).map_err(|error| SqliteJournalError::Cas {
                detail: error.to_string(),
            })?;
            missing_blobs = pending.cas_candidates.len() as u64;
        } else if !pending.cas_candidates.is_empty() {
            let store_id = store_id.ok_or(SqliteJournalError::CasStoreNotBound)?;
            let store = match CasStore::create_or_open(cas_root, &database_id, Some(&store_id)) {
                Ok(store) => Some(store),
                // The marker and root have already been checked by create_or_open
                // before this error, so an absent objects directory means all
                // bound final entries have already been removed.
                Err(crate::cas::CasError::BoundObjectsDirectoryMissing) => {
                    missing_blobs += pending.cas_candidates.len() as u64;
                    None
                }
                Err(error) => {
                    return Err(SqliteJournalError::Cas {
                        detail: error.to_string(),
                    });
                }
            };
            if let Some(store) = store.as_ref() {
                for candidate in &pending.cas_candidates {
                    let digest = Sha256Digest::from_lower_hex(&candidate.digest)
                        .map_err(|_| corrupt("pending CAS candidate digest is invalid"))?;
                    match store
                        .unlink_final(&digest, candidate.size_bytes)
                        .map_err(|error| SqliteJournalError::Cas {
                            detail: error.to_string(),
                        })? {
                        true => removed_blobs += 1,
                        false => missing_blobs += 1,
                    }
                }
            }
        }
        let final_transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let mut latest = load_pending_delete(&final_transaction)?
            .ok_or(SqliteJournalError::SessionDeleteOperationMismatch)?;
        if latest.operation_id != operation_id {
            return Err(SqliteJournalError::SessionDeleteOperationMismatch);
        }
        latest.cas_candidates.clear();
        store_pending_delete(&final_transaction, &latest)?;
        let remaining_cas_candidates = latest.cas_candidates.len() as u64;
        let pending_remains =
            !latest.child_candidates.is_empty() || !latest.coding_roots.is_empty();
        final_transaction.commit().map_err(map_sqlite)?;
        Ok(SessionDeleteCleanupProgress {
            removed_blobs,
            missing_blobs,
            retained_blobs,
            remaining_cas_candidates,
            pending: pending_remains,
        })
    }

    /// Record successful or intentionally retained child cleanup. Paths are
    /// never persisted; callers derive them from the safe kind and Session ID.
    pub fn update_pending_child(
        database_path: impl AsRef<Path>,
        operation_id: &str,
        kind: DeleteChildKind,
        id: &SessionId,
    ) -> Result<PendingSessionDelete, SqliteJournalError> {
        let mut connection = open_read_write(database_path.as_ref())?;
        configure_connection(&connection)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let mut pending = load_pending_delete(&transaction)?
            .ok_or(SqliteJournalError::SessionDeleteOperationMismatch)?;
        if pending.operation_id != operation_id {
            return Err(SqliteJournalError::SessionDeleteOperationMismatch);
        }
        let original = pending.child_candidates.len();
        pending
            .child_candidates
            .retain(|candidate| candidate.kind != kind || candidate.id != *id);
        if pending.child_candidates.len() == original {
            return Err(SqliteJournalError::SessionDeleteOperationMismatch);
        }
        store_pending_delete(&transaction, &pending)?;
        transaction.commit().map_err(map_sqlite)?;
        Ok(pending)
    }

    /// Retain the original root facts, including a child binding after root cleanup.
    pub fn retain_pending_coding_root(
        database_path: impl AsRef<Path>,
        operation_id: &str,
        parent: &SessionId,
        child: &str,
        reason: &str,
    ) -> Result<PendingSessionDelete, SqliteJournalError> {
        if reason.trim().is_empty() || reason.len() > 8192 {
            return Err(corrupt("retained coding root requires a bounded reason"));
        }
        update_pending_coding_root(
            database_path.as_ref(),
            operation_id,
            parent,
            child,
            Some(reason),
        )
    }

    /// Confirm cleanup after verifying absence of surviving references and worker/effect quiescence.
    /// Unless the root is durably Released, the caller must also verify this data
    /// group's root identity, remove the original root, and synchronize its container.
    /// A Released root needs no further access to its original workspace.
    pub fn complete_pending_coding_root_cleanup(
        database_path: impl AsRef<Path>,
        operation_id: &str,
        parent: &SessionId,
        child: &str,
    ) -> Result<PendingSessionDelete, SqliteJournalError> {
        update_pending_coding_root(database_path.as_ref(), operation_id, parent, child, None)
    }

    /// Remove the pending record only when all saved physical cleanup is done.
    pub fn finish_pending_session_delete(
        database_path: impl AsRef<Path>,
        operation_id: &str,
    ) -> Result<(), SqliteJournalError> {
        let mut connection = open_read_write(database_path.as_ref())?;
        configure_connection(&connection)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let pending = load_pending_delete(&transaction)?
            .ok_or(SqliteJournalError::SessionDeleteOperationMismatch)?;
        if pending.operation_id != operation_id {
            return Err(SqliteJournalError::SessionDeleteOperationMismatch);
        }
        if !pending.child_candidates.is_empty()
            || !pending.coding_roots.is_empty()
            || !pending.cas_candidates.is_empty()
        {
            return Err(SqliteJournalError::SessionDeletePending);
        }
        transaction
            .execute("DELETE FROM pending_session_delete WHERE singleton = 1", [])
            .map_err(map_sqlite)?;
        transaction.commit().map_err(map_sqlite)
    }

    /// Enumerate durable child references currently owned by surviving main
    /// Sessions. Used by explicit retry before deleting saved child candidates.
    pub fn current_child_references(
        database_path: impl AsRef<Path>,
    ) -> Result<Vec<DeleteChildReference>, SqliteJournalError> {
        let connection = open_read_only(database_path.as_ref())?;
        validate_database_contract(&connection)?;
        validate_foreign_keys(&connection)?;
        let persisted = collect_persisted_blob_references(&connection)?;
        let owners = persisted
            .sessions
            .iter()
            .map(|session| session.session_id.clone())
            .collect();
        collect_child_references(&connection, &persisted.sessions, &owners)
    }
}

/// Unlink one saved child CAS candidate from its identity-bound store after
/// the child database has been removed. The caller supplies a derived sibling
/// CAS path; the marker and anchored namespace must match the saved identities.
pub fn unlink_bound_cas_candidate(
    cas_root: impl AsRef<Path>,
    database_id: &str,
    store_id: &str,
    candidate: &DeleteCasCandidate,
) -> Result<bool, SqliteJournalError> {
    match std::fs::symlink_metadata(cas_root.as_ref()) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            CasStore::sync_absent_root(cas_root.as_ref()).map_err(|error| {
                SqliteJournalError::Cas {
                    detail: error.to_string(),
                }
            })?;
            return Ok(false);
        }
        Err(error) => {
            return Err(SqliteJournalError::Sqlite {
                detail: error.to_string(),
            });
        }
    }
    let digest = Sha256Digest::from_lower_hex(&candidate.digest)
        .map_err(|_| corrupt("pending child CAS candidate digest is invalid"))?;
    let store = match CasStore::create_or_open(cas_root.as_ref(), database_id, Some(store_id)) {
        Ok(store) => store,
        Err(crate::cas::CasError::BoundObjectsDirectoryMissing) => return Ok(false),
        Err(error) => {
            return Err(SqliteJournalError::Cas {
                detail: error.to_string(),
            });
        }
    };
    store
        .unlink_final(&digest, candidate.size_bytes)
        .map_err(|error| SqliteJournalError::Cas {
            detail: error.to_string(),
        })
}

#[derive(Serialize)]
struct ChildScopeTokenFacts<'a> {
    version: &'static str,
    kind: DeleteChildKind,
    id: &'a SessionId,
    parent_session_id: &'a SessionId,
    database_id: &'a str,
    scope_token: &'a str,
}

#[derive(Serialize)]
struct MainScopeTokenFacts<'a> {
    version: &'static str,
    database_id: String,
    target: &'a SessionId,
    selected: &'a [DeleteSessionSummary],
    selected_child_refs: &'a [DeleteChildReference],
    surviving_child_refs: &'a [DeleteChildReference],
    coding_roots: &'a [PendingCodingRootCandidate],
    all_cas_references: Vec<(String, u64)>,
    reclaimable_blobs: &'a [DeleteCasCandidate],
    record_counts: &'a BTreeMap<String, u64>,
    unresolved: &'a [DeleteUnresolvedSummary],
    mutable_state_digest: String,
}

fn open_read_only(path: &Path) -> Result<Connection, SqliteJournalError> {
    if !path.exists() {
        return Err(SqliteJournalError::DatabaseNotFound {
            path: path.to_path_buf(),
        });
    }
    let connection =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(map_sqlite)?;
    configure_busy_timeout(&connection)?;
    Ok(connection)
}

fn open_read_write(path: &Path) -> Result<Connection, SqliteJournalError> {
    if !path.exists() {
        return Err(SqliteJournalError::DatabaseNotFound {
            path: path.to_path_buf(),
        });
    }
    let connection =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(map_sqlite)?;
    configure_busy_timeout(&connection)?;
    validate_database_header(&connection)?;
    Ok(connection)
}

fn cas_store_identity(connection: &Connection) -> Result<Option<String>, SqliteJournalError> {
    let store_id = connection
        .query_row(
            "SELECT store_id FROM cas_store_binding WHERE singleton = 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    if let Some(value) = &store_id {
        Sha256Digest::from_lower_hex(value)
            .map_err(|_| corrupt("CAS store identity is not lowercase SHA-256"))?;
    }
    Ok(store_id)
}

fn pending_delete_exists(connection: &Connection) -> Result<bool, SqliteJournalError> {
    connection
        .query_row(
            "SELECT 1 FROM pending_session_delete WHERE singleton = 1",
            [],
            |_| Ok(()),
        )
        .optional()
        .map(|row| row.is_some())
        .map_err(map_sqlite)
}

fn compute_delete_scope(
    connection: &Connection,
    target: &SessionId,
) -> Result<SessionDeleteScope, SqliteJournalError> {
    let persisted = collect_persisted_blob_references(connection)?;
    let target_exists = persisted
        .sessions
        .iter()
        .any(|session| session.session_id == *target);
    if !target_exists {
        return Err(SqliteJournalError::SessionNotFound {
            session_id: target.clone(),
        });
    }
    let selected_ids = connection
        .prepare(
            "WITH RECURSIVE selected(session_id, depth) AS (
                 SELECT session_id, 0 FROM runtime_sessions WHERE session_id = ?1
                 UNION ALL
                 SELECT child.session_id, selected.depth + 1
                 FROM runtime_sessions AS child
                 JOIN selected ON child.parent_session_id = selected.session_id
             )
             SELECT session_id FROM selected ORDER BY depth DESC, session_id",
        )
        .and_then(|mut statement| {
            statement
                .query_map([target.as_str()], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(map_sqlite)?
        .into_iter()
        .map(|raw| SessionId::new(raw).map_err(|error| corrupt(error.to_string())))
        .collect::<Result<Vec<_>, _>>()?;
    let selected_set = selected_ids.iter().cloned().collect::<HashSet<_>>();
    let mut records_by_session = BTreeMap::<String, u64>::new();
    let mut selected = Vec::with_capacity(selected_ids.len());
    let mut all_references = BTreeMap::<String, u64>::new();
    let mut selected_references = BTreeMap::<String, u64>::new();
    let mut surviving_references = HashSet::<String>::new();
    let session_by_id = persisted
        .sessions
        .iter()
        .map(|session| (session.session_id.as_str().to_owned(), session))
        .collect::<HashMap<_, _>>();
    // Reference catalogs are ordered by their persisted Session ID. Preserve
    // the same order for the selected summaries as the recursive closure so
    // the scope fingerprint is stable across calls.
    for session in &persisted.sessions {
        for (digest, reference) in &session.references.by_digest {
            let value = digest.to_lower_hex();
            let size = reference.size_bytes();
            if let Some(old) = all_references.insert(value.clone(), size)
                && old != size
            {
                return Err(corrupt(format!(
                    "CAS digest {value} has conflicting persisted sizes"
                )));
            }
            if selected_set.contains(&session.session_id) {
                selected_references.insert(value.clone(), size);
            } else {
                surviving_references.insert(value);
            }
        }
    }
    for session_id in &selected_ids {
        let session = session_by_id
            .get(session_id.as_str())
            .ok_or_else(|| corrupt("selected Session is missing from persisted references"))?;
        let per_session_counts = session_record_counts(connection, &session.session_id)?;
        let record_count = per_session_counts.values().sum();
        for (table, count) in per_session_counts {
            if count != 0 {
                *records_by_session.entry(table).or_default() += count;
            }
        }
        let header = load_session_header(connection, &session.session_id)?;
        let projection = &session.projection;
        let unresolved = session_unresolved(connection, session)?;
        let cursor: i64 = connection
            .query_row(
                "SELECT last_event_sequence FROM runtime_projection WHERE session_id = ?1",
                [session.session_id.as_str()],
                |row| row.get(0),
            )
            .map_err(map_sqlite)?;
        selected.push(DeleteSessionSummary {
            session_id: session.session_id.clone(),
            revision: projection.revision(),
            cursor: EventSequence(from_sqlite_u64(cursor, "session event cursor")?),
            parent_session_id: header
                .lineage
                .as_ref()
                .map(|lineage| lineage.parent_session_id().clone()),
            parent_checkpoint_id: header
                .lineage
                .as_ref()
                .map(|lineage| lineage.parent_checkpoint_id().as_str().to_owned()),
            record_count,
            unresolved,
        });
    }
    let mut record_counts = BTreeMap::<String, u64>::new();
    for (table, count) in records_by_session {
        record_counts.insert(table, count);
    }
    for (digest, size) in load_cas_blob_metadata(connection)? {
        let key = digest.to_lower_hex();
        if let Some(referenced) = all_references.get(&key)
            && *referenced != size
        {
            return Err(corrupt(format!(
                "CAS catalog size for {key} conflicts with its reference"
            )));
        }
    }
    let reclaimable_blobs = selected_references
        .into_iter()
        .filter(|(digest, _)| !surviving_references.contains(digest))
        .map(|(digest, size_bytes)| DeleteCasCandidate { digest, size_bytes })
        .collect::<Vec<_>>();
    let selected_child_refs =
        collect_child_references(connection, &persisted.sessions, &selected_set)?;
    let surviving_ids = persisted
        .sessions
        .iter()
        .filter(|session| !selected_set.contains(&session.session_id))
        .map(|session| session.session_id.clone())
        .collect::<HashSet<_>>();
    let surviving_child_refs =
        collect_child_references(connection, &persisted.sessions, &surviving_ids)?;
    let coding_roots = collect_coding_roots(connection, &selected_ids)?;
    let mut unresolved = Vec::new();
    for summary in &selected {
        merge_unresolved(&mut unresolved, &summary.unresolved);
    }
    let mutable_state_digest = mutable_state_digest(connection, &selected_ids)?;
    let all_cas_references = all_references.into_iter().collect();
    let token_facts = MainScopeTokenFacts {
        version: "skein-session-delete-scope-v1",
        database_id: database_storage_identity(connection)?,
        target,
        selected: &selected,
        selected_child_refs: &selected_child_refs,
        surviving_child_refs: &surviving_child_refs,
        coding_roots: &coding_roots,
        all_cas_references,
        reclaimable_blobs: &reclaimable_blobs,
        record_counts: &record_counts,
        unresolved: &unresolved,
        mutable_state_digest,
    };
    let scope_token = fingerprint(&token_facts)?;
    Ok(SessionDeleteScope {
        selected_sessions: selected,
        selected_child_refs,
        surviving_child_refs,
        coding_roots,
        reclaimable_blobs,
        unresolved,
        record_counts,
        scope_token,
    })
}

fn collect_coding_roots(
    connection: &Connection,
    sessions: &[SessionId],
) -> Result<Vec<PendingCodingRootCandidate>, SqliteJournalError> {
    let mut roots = Vec::new();
    for session in sessions {
        let mut statement = connection
            .prepare(
                "SELECT child_session_id FROM background_coding_roots
             WHERE session_id = ?1 ORDER BY child_session_id",
            )
            .map_err(map_sqlite)?;
        let children = statement
            .query_map([session.as_str()], |row| row.get::<_, String>(0))
            .map_err(map_sqlite)?;
        for child in children {
            let child = child.map_err(map_sqlite)?;
            let root = super::coding_tasks::load_coding_root(connection, session.as_str(), &child)?;
            let unsettled = connection
                .query_row(
                    "SELECT task_id, state FROM background_coding_tasks
                 WHERE session_id = ?1 AND child_session_id = ?2
                 AND state IN ('preparing','running','stop_requested','outcome_unknown') LIMIT 1",
                    params![session.as_str(), child],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(map_sqlite)?;
            let retained_reason = unsettled.as_ref().map(|(task, state)| {
                format!("coding task {task} is {state}; worker stop is not confirmed")
            });
            roots.push(PendingCodingRootCandidate {
                parent_session_id: session.clone(),
                root,
                has_unsettled_task: unsettled.is_some(),
                retained_reason,
            });
        }
    }
    Ok(roots)
}

fn update_pending_coding_root(
    path: &Path,
    operation_id: &str,
    parent: &SessionId,
    child: &str,
    reason: Option<&str>,
) -> Result<PendingSessionDelete, SqliteJournalError> {
    let mut connection = open_read_write(path)?;
    configure_connection(&connection)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sqlite)?;
    let mut pending = load_pending_delete(&transaction)?
        .ok_or(SqliteJournalError::SessionDeleteOperationMismatch)?;
    if pending.operation_id != operation_id {
        return Err(SqliteJournalError::SessionDeleteOperationMismatch);
    }
    let index = pending.coding_roots.iter().position(|candidate| {
        candidate.parent_session_id == *parent && candidate.root.spec.child_session_id == child
    });
    match (index, reason) {
        (Some(index), Some(reason)) => {
            pending.coding_roots[index].retained_reason = Some(reason.to_owned())
        }
        (Some(index), None) => {
            pending.coding_roots.remove(index);
        }
        (None, Some(reason)) => {
            let saved = pending
                .child_candidates
                .iter_mut()
                .filter(|candidate| {
                    candidate.kind == DeleteChildKind::Coding && candidate.id.as_str() == child
                })
                .filter_map(|candidate| candidate.coding_root.as_mut())
                .find(|root| root.parent_session_id == *parent)
                .ok_or(SqliteJournalError::SessionDeleteOperationMismatch)?;
            saved.retained_reason = Some(reason.to_owned());
        }
        (None, None) => return Err(SqliteJournalError::SessionDeleteOperationMismatch),
    }
    store_pending_delete(&transaction, &pending)?;
    transaction.commit().map_err(|error| {
        SqliteJournalError::SessionDeleteCommitOutcomeUnknown {
            operation_id: operation_id.to_owned(),
            detail: error.to_string(),
        }
    })?;
    Ok(pending)
}

const SESSION_RECORD_TABLES: &[&str] = &[
    "runtime_sessions",
    "runtime_projection",
    "runtime_commands",
    "execution_events",
    "semantic_ledger",
    "checkpoint_workspace_bindings",
    "checkpoints",
    "follow_up_queue",
    "session_input_drafts",
    "session_input_materials",
    "recovered_inputs",
    "session_recovery_edits",
    "session_goals",
    "goal_pending_requests",
    "background_research_tasks",
    "background_process_tasks",
    "background_coding_tasks",
    "background_coding_roots",
    "background_process_task_output",
    "tool_output_artifacts",
    "web_source_artifacts",
    "mcp_result_artifacts",
    "managed_mutations",
    "mutation_blob_refs",
    "managed_mutation_phases",
    "workspace_root_bindings",
];

fn count_session_rows(
    connection: &Connection,
    table: &str,
    session_id: &SessionId,
) -> Result<u64, SqliteJournalError> {
    let sql = format!("SELECT count(*) FROM {table} WHERE session_id = ?1");
    let count: i64 = connection
        .query_row(&sql, [session_id.as_str()], |row| row.get(0))
        .map_err(map_sqlite)?;
    from_sqlite_u64(count, "session record count")
}

fn session_record_counts(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<BTreeMap<String, u64>, SqliteJournalError> {
    SESSION_RECORD_TABLES
        .iter()
        .map(|table| {
            Ok((
                (*table).to_owned(),
                count_session_rows(connection, table, session_id)?,
            ))
        })
        .collect()
}

fn session_unresolved(
    connection: &Connection,
    session: &PersistedSessionBlobReferences,
) -> Result<Vec<DeleteUnresolvedSummary>, SqliteJournalError> {
    let mut counts = BTreeMap::<DeleteUnresolvedKind, u64>::new();
    if let Some(turn) = session.projection.current_turn() {
        match turn.terminal() {
            None => *counts.entry(DeleteUnresolvedKind::ActiveTurn).or_default() += 1,
            Some(codepursuit_core::TurnTerminalState::RecoveryRequired) => {
                *counts
                    .entry(DeleteUnresolvedKind::RecoveryRequired)
                    .or_default() += 1;
            }
            _ => {}
        }
        let unknown = session
            .records
            .iter()
            .flat_map(|transaction| transaction.events())
            .filter(|record| {
                matches!(
                    record.event(),
                    codepursuit_core::ReducerEvent::ToolEffectOutcomeRecorded {
                        outcome: codepursuit_protocol::EffectOutcome::OutcomeUnknown,
                        ..
                    }
                )
            })
            .count() as u64;
        if unknown != 0 {
            counts.insert(DeleteUnresolvedKind::UnknownOutcome, unknown);
        }
    }
    let mutation_count = session
        .projection
        .managed_mutation_states()
        .filter(|(_, status, _)| {
            matches!(
                status,
                codepursuit_core::ManagedMutationStatus::Prepared
                    | codepursuit_core::ManagedMutationStatus::Applied
                    | codepursuit_core::ManagedMutationStatus::RecoveryRequired
            )
        })
        .count() as u64;
    if mutation_count != 0 {
        counts.insert(DeleteUnresolvedKind::UnsettledMutation, mutation_count);
    }
    let pending_goals = scalar_count(
        connection,
        "SELECT count(*) FROM goal_pending_requests WHERE session_id = ?1",
        session.session_id.as_str(),
    )?;
    if pending_goals != 0 {
        counts.insert(DeleteUnresolvedKind::PendingGoalRequest, pending_goals);
    }
    let research = scalar_count(
        connection,
        "SELECT count(*) FROM background_research_tasks
         WHERE session_id = ?1 AND state IN ('running','stop_requested','outcome_unknown')",
        session.session_id.as_str(),
    )?;
    if research != 0 {
        counts.insert(DeleteUnresolvedKind::BackgroundResearch, research);
    }
    let process = scalar_count(
        connection,
        "SELECT count(*) FROM background_process_tasks
         WHERE session_id = ?1 AND state IN ('starting','running','stop_requested','outcome_unknown')",
        session.session_id.as_str(),
    )?;
    if process != 0 {
        counts.insert(DeleteUnresolvedKind::BackgroundProcess, process);
    }
    let coding = scalar_count(
        connection,
        "SELECT (SELECT count(*) FROM background_coding_tasks
          WHERE session_id = ?1 AND state IN ('preparing','running','stop_requested','outcome_unknown')) +
         (SELECT count(*) FROM background_coding_roots AS roots
          WHERE roots.session_id = ?1 AND roots.lifetime IN ('release_pending','outcome_unknown')
            AND NOT EXISTS (SELECT 1 FROM background_coding_tasks AS tasks
              WHERE tasks.session_id = roots.session_id AND tasks.child_session_id = roots.child_session_id
                AND tasks.state IN ('preparing','running','stop_requested','outcome_unknown')))",
        session.session_id.as_str(),
    )?;
    if coding != 0 {
        counts.insert(DeleteUnresolvedKind::BackgroundCoding, coding);
    }
    Ok(counts
        .into_iter()
        .map(|(kind, count)| DeleteUnresolvedSummary { kind, count })
        .collect())
}

fn scalar_count(
    connection: &Connection,
    sql: &str,
    session_id: &str,
) -> Result<u64, SqliteJournalError> {
    let count: i64 = connection
        .query_row(sql, [session_id], |row| row.get(0))
        .map_err(map_sqlite)?;
    from_sqlite_u64(count, "unresolved Session record count")
}

fn collect_child_references(
    connection: &Connection,
    sessions: &[PersistedSessionBlobReferences],
    owners: &HashSet<SessionId>,
) -> Result<Vec<DeleteChildReference>, SqliteJournalError> {
    let mut output = BTreeMap::new();
    for session in sessions
        .iter()
        .filter(|session| owners.contains(&session.session_id))
    {
        let mut statement = connection
            .prepare("SELECT child_session_id FROM background_research_tasks WHERE session_id = ?1")
            .map_err(map_sqlite)?;
        let rows = statement
            .query_map([session.session_id.as_str()], |row| row.get::<_, String>(0))
            .map_err(map_sqlite)?;
        for row in rows {
            let child_session_id = SessionId::new(row.map_err(map_sqlite)?)
                .map_err(|error| corrupt(error.to_string()))?;
            validate_child_id(DeleteChildKind::Research, &child_session_id)?;
            insert_child_reference(
                &mut output,
                DeleteChildReference {
                    parent_session_id: session.session_id.clone(),
                    kind: DeleteChildKind::Research,
                    child_session_id,
                },
            );
        }
        let mut statement = connection
            .prepare("SELECT child_session_id FROM background_coding_roots WHERE session_id = ?1")
            .map_err(map_sqlite)?;
        let rows = statement
            .query_map([session.session_id.as_str()], |row| row.get::<_, String>(0))
            .map_err(map_sqlite)?;
        for row in rows {
            let child_session_id = SessionId::new(row.map_err(map_sqlite)?)
                .map_err(|error| corrupt(error.to_string()))?;
            validate_child_id(DeleteChildKind::Coding, &child_session_id)?;
            insert_child_reference(
                &mut output,
                DeleteChildReference {
                    parent_session_id: session.session_id.clone(),
                    kind: DeleteChildKind::Coding,
                    child_session_id,
                },
            );
        }
        collect_ledger_child_references(session, &mut output)?;
    }
    Ok(output.into_values().collect())
}

fn collect_ledger_child_references(
    session: &PersistedSessionBlobReferences,
    output: &mut BTreeMap<(String, DeleteChildKind, String), DeleteChildReference>,
) -> Result<(), SqliteJournalError> {
    let mut operations =
        HashMap::<(String, String, String), (DeleteChildKind, Option<SessionId>)>::new();
    for entry in session
        .records
        .iter()
        .flat_map(|transaction| transaction.ledger())
    {
        match entry {
            SemanticLedgerEntry::ReviewStarted { review } => {
                let child_session_id = review.child_session_id.clone();
                validate_child_id(DeleteChildKind::Research, &child_session_id)?;
                insert_child_reference(
                    output,
                    DeleteChildReference {
                        parent_session_id: session.session_id.clone(),
                        kind: DeleteChildKind::Research,
                        child_session_id,
                    },
                );
            }
            SemanticLedgerEntry::CanonicalToolIntentRecorded {
                turn_id,
                attempt_id,
                tool_call_id,
                intent,
                ..
            } => {
                let kind = match intent.normalized_operation() {
                    "agent.coding" => DeleteChildKind::Coding,
                    "agent.research" => DeleteChildKind::Research,
                    _ => continue,
                };
                let args: serde_json::Value = serde_json::from_str(intent.normalized_arguments())
                    .map_err(|error| {
                    corrupt(format!(
                        "canonical child-tool arguments are invalid: {error}"
                    ))
                })?;
                let child = args
                    .get("child_session_id")
                    .and_then(serde_json::Value::as_str)
                    .map(|raw| {
                        SessionId::new(raw.to_owned()).map_err(|error| corrupt(error.to_string()))
                    })
                    .transpose()?;
                operations.insert(
                    (
                        turn_id.as_str().to_owned(),
                        attempt_id.as_str().to_owned(),
                        tool_call_id.as_str().to_owned(),
                    ),
                    (kind, child),
                );
            }
            SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
                turn_id,
                attempt_id,
                tool_call_id,
                outcome,
                ..
            } => {
                let key = (
                    turn_id.as_str().to_owned(),
                    attempt_id.as_str().to_owned(),
                    tool_call_id.as_str().to_owned(),
                );
                let Some((kind, argument_child)) = operations.get(&key) else {
                    continue;
                };
                let mut ids = HashSet::new();
                if let Some(child) = argument_child {
                    ids.insert(child.clone());
                }
                for result in canonical_outcome_results(outcome) {
                    if let Ok(value) =
                        serde_json::from_str::<serde_json::Value>(result.content().as_str())
                        && let Some(raw) = kind.result_id(&value)
                    {
                        ids.insert(
                            SessionId::new(raw.to_owned())
                                .map_err(|error| corrupt(error.to_string()))?,
                        );
                    }
                }
                for child_session_id in ids {
                    validate_child_id(*kind, &child_session_id)?;
                    insert_child_reference(
                        output,
                        DeleteChildReference {
                            parent_session_id: session.session_id.clone(),
                            kind: *kind,
                            child_session_id,
                        },
                    );
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn insert_child_reference(
    output: &mut BTreeMap<(String, DeleteChildKind, String), DeleteChildReference>,
    reference: DeleteChildReference,
) {
    let key = (
        reference.parent_session_id.as_str().to_owned(),
        reference.kind,
        reference.child_session_id.as_str().to_owned(),
    );
    output.insert(key, reference);
}

fn canonical_outcome_results(
    outcome: &codepursuit_protocol::CanonicalToolOutcome,
) -> Vec<&ToolResult> {
    match outcome {
        codepursuit_protocol::CanonicalToolOutcome::Effect(effect) => {
            effect.result.iter().collect()
        }
        codepursuit_protocol::CanonicalToolOutcome::Effects(effects) => effects
            .effects()
            .iter()
            .filter_map(|effect| match effect {
                codepursuit_protocol::EffectDisposition::Observed(observed) => {
                    observed.result.as_ref()
                }
                codepursuit_protocol::EffectDisposition::NotExecuted(_) => None,
            })
            .collect(),
        codepursuit_protocol::CanonicalToolOutcome::NotExecuted(_) => Vec::new(),
    }
}

fn mutable_state_digest(
    connection: &Connection,
    session_ids: &[SessionId],
) -> Result<String, SqliteJournalError> {
    let mut facts = Vec::<(String, String, String)>::new();
    for session_id in session_ids {
        for (table, sql) in [
            (
                "draft",
                "SELECT CAST(version AS TEXT), input || char(0) || attachments_json FROM session_input_drafts WHERE session_id = ?1",
            ),
            (
                "materials",
                "SELECT material_id, source_blob_json FROM session_input_materials WHERE session_id = ?1 ORDER BY material_id",
            ),
            (
                "recovery",
                "SELECT recovery_id, CAST(version AS TEXT) || char(0) || input || char(0) || payload_json || char(0) || CASE WHEN submission_json IS NULL THEN '0' ELSE '1' || submission_json END FROM recovered_inputs WHERE session_id = ?1 ORDER BY ordinal",
            ),
            (
                "recovery-edit",
                "SELECT recovery_id, CAST(base_version AS TEXT) || char(0) || CAST(edit_version AS TEXT) || char(0) || input || char(0) || attachments_json FROM session_recovery_edits WHERE session_id = ?1",
            ),
            (
                "queue",
                "SELECT queue_id, kind || char(0) || input || char(0) || attachments_json FROM follow_up_queue WHERE session_id = ?1 ORDER BY ordinal",
            ),
            (
                "goals",
                "SELECT generation, objective || char(0) || status || char(0) || coalesce(reason,'') FROM session_goals WHERE session_id = ?1",
            ),
            (
                "goal-requests",
                "SELECT generation, request_sequence || char(0) || attempt_id || char(0) || scope FROM goal_pending_requests WHERE session_id = ?1 ORDER BY generation, request_sequence",
            ),
            (
                "research",
                "SELECT task_id, child_session_id || char(0) || state || char(0) || coalesce(terminal_json,'') FROM background_research_tasks WHERE session_id = ?1 ORDER BY task_id",
            ),
            (
                "process",
                "SELECT task_id, state || char(0) || ready || char(0) || coalesce(terminal_json,'') FROM background_process_tasks WHERE session_id = ?1 ORDER BY task_id",
            ),
            (
                "coding-task",
                "SELECT task_id, json_array(child_session_id, turn_id, attempt_id, tool_call_id, effect_id, intent_digest, task, acceptance, model, effort, child_turn_id, start_command_id, start_sequence, observed_end_sequence, state, terminal_json, admitted_at_milliseconds, deadline_at_milliseconds, updated_at_milliseconds, parent_acknowledged_at_milliseconds) FROM background_coding_tasks WHERE session_id = ?1 ORDER BY task_id",
            ),
            (
                "coding-root",
                "SELECT child_session_id, json_array(root_owner_task_id, base_commit, object_format, materialization_policy_json, owner_container_path, owner_container_identity_json, workspace_id, root_identity_json, setup_phase, lifetime, created_at_milliseconds, updated_at_milliseconds) FROM background_coding_roots WHERE session_id = ?1 ORDER BY child_session_id",
            ),
            (
                "session",
                "SELECT name, descriptor_json FROM runtime_sessions WHERE session_id = ?1",
            ),
        ] {
            let mut statement = connection.prepare(sql).map_err(map_sqlite)?;
            let rows = statement
                .query_map([session_id.as_str()], |row| {
                    let first = format!("{:?}", row.get_ref(0)?);
                    let second = format!("{:?}", row.get_ref(1)?);
                    Ok((first, second))
                })
                .map_err(map_sqlite)?;
            for row in rows {
                let (first, second) = row.map_err(map_sqlite)?;
                facts.push((
                    session_id.as_str().to_owned(),
                    table.to_owned(),
                    format!("{first}\0{second}"),
                ));
            }
        }
    }
    fingerprint(&facts)
}

fn validate_child_id(kind: DeleteChildKind, id: &SessionId) -> Result<(), SqliteJournalError> {
    let prefix = match kind {
        DeleteChildKind::Research => "research-",
        DeleteChildKind::Coding => "coding-",
    };
    if !id.as_str().starts_with(prefix) {
        return Err(corrupt(format!(
            "{} child Session ID has the wrong canonical prefix",
            kind.as_str()
        )));
    }
    Ok(())
}

fn merge_unresolved(
    target: &mut Vec<DeleteUnresolvedSummary>,
    additional: &[DeleteUnresolvedSummary],
) {
    let mut values = target
        .iter()
        .map(|item| (item.kind, item.count))
        .collect::<BTreeMap<_, _>>();
    for item in additional {
        *values.entry(item.kind).or_default() += item.count;
    }
    *target = values
        .into_iter()
        .filter(|(_, count)| *count != 0)
        .map(|(kind, count)| DeleteUnresolvedSummary { kind, count })
        .collect();
}

fn exclusive_child_ids(
    scope: &SessionDeleteScope,
    children: &[DeleteChildRef],
) -> HashSet<(DeleteChildKind, SessionId)> {
    let selected = scope
        .selected_sessions
        .iter()
        .map(|item| item.session_id.clone())
        .collect::<HashSet<_>>();
    let surviving = scope
        .surviving_child_refs
        .iter()
        .map(|item| (item.kind, item.child_session_id.clone()))
        .collect::<HashSet<_>>();
    children
        .iter()
        .filter(|child| {
            selected.contains(&child.parent_session_id)
                && !surviving.contains(&(child.kind, child.id.clone()))
                && child.expected_scope != "retained-reference-v1"
        })
        .map(|child| (child.kind, child.id.clone()))
        .collect()
}

fn sorted_child_refs(mut children: Vec<DeleteChildRef>) -> Vec<DeleteChildRef> {
    children.sort_by(|left, right| {
        (left.kind, left.id.as_str(), left.parent_session_id.as_str()).cmp(&(
            right.kind,
            right.id.as_str(),
            right.parent_session_id.as_str(),
        ))
    });
    children
}

fn validate_child_ref_coverage(
    scope: &SessionDeleteScope,
    children: &[DeleteChildRef],
) -> Result<(), SqliteJournalError> {
    let selected = scope
        .selected_sessions
        .iter()
        .map(|summary| summary.session_id.clone())
        .collect::<HashSet<_>>();
    let surviving = scope
        .surviving_child_refs
        .iter()
        .map(|reference| (reference.kind, reference.child_session_id.clone()))
        .collect::<HashSet<_>>();
    let mut seen = HashSet::new();
    for child in children {
        validate_child_id(child.kind, &child.id)?;
        if !seen.insert((
            child.kind,
            child.id.clone(),
            child.parent_session_id.clone(),
        )) {
            return Err(corrupt("duplicate child database scope"));
        }
        if !selected.contains(&child.parent_session_id)
            && !scope
                .surviving_child_refs
                .iter()
                .any(|reference| reference.parent_session_id == child.parent_session_id)
        {
            return Err(corrupt(
                "child scope parent is outside the validated Session database",
            ));
        }
        match child.expected_scope.as_str() {
            "retained-reference-v1" => {
                if child.database_id.is_some()
                    || child.cas_store_id.is_some()
                    || !child.cas_candidates.is_empty()
                    || !child.unresolved.is_empty()
                {
                    return Err(corrupt(
                        "retained-only child reference carries cleanup facts",
                    ));
                }
            }
            "absent-v1" => {
                if child.database_id.is_some()
                    || child.cas_store_id.is_some()
                    || !child.cas_candidates.is_empty()
                {
                    return Err(corrupt("absent child reference carries database facts"));
                }
            }
            _ if child.database_id.is_none() => {
                return Err(corrupt("validated child scope has no database identity"));
            }
            _ => {}
        }
    }
    for reference in scope
        .selected_child_refs
        .iter()
        .chain(&scope.surviving_child_refs)
    {
        if !seen.contains(&(
            reference.kind,
            reference.child_session_id.clone(),
            reference.parent_session_id.clone(),
        )) {
            return Err(SqliteJournalError::SessionDeleteScopeStale);
        }
    }
    for child in children {
        if !selected.contains(&child.parent_session_id)
            && !surviving.contains(&(child.kind, child.id.clone()))
        {
            return Err(corrupt(
                "extra child reference has no selected or surviving owner",
            ));
        }
    }
    Ok(())
}

fn combined_scope_token(
    main_scope: &str,
    children: &[DeleteChildRef],
) -> Result<String, SqliteJournalError> {
    fingerprint(&("skein-session-delete-combined-v1", main_scope, children))
}

fn fingerprint(value: &impl Serialize) -> Result<String, SqliteJournalError> {
    let bytes = serde_json::to_vec(value).map_err(codec_error)?;
    let digest = Sha256::digest(bytes);
    Ok(format!("v1:{}", hex_encode(&digest)))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        result.push(char::from(HEX[usize::from(byte >> 4)]));
        result.push(char::from(HEX[usize::from(byte & 0xf)]));
    }
    result
}

fn codec_error(error: serde_json::Error) -> SqliteJournalError {
    SqliteJournalError::Codec {
        detail: error.to_string(),
    }
}

fn new_operation_id(database_id: &str, target: &SessionId, scope: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let mut hasher = Sha256::new();
    hasher.update(b"skein-session-delete-operation-v1");
    hasher.update(database_id.as_bytes());
    hasher.update(target.as_str().as_bytes());
    hasher.update(scope.as_bytes());
    hasher.update(std::process::id().to_be_bytes());
    hasher.update(
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .to_be_bytes(),
    );
    hasher.update(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_be_bytes(),
    );
    format!("delete-{}", hex_encode(&hasher.finalize()))
}

fn delete_session_rows(
    connection: &Connection,
    sessions: &[SessionId],
) -> Result<(), SqliteJournalError> {
    // Descendants are already depth-sorted before their ancestors.
    for table in [
        "goal_pending_requests",
        "session_goals",
        "background_process_task_output",
        "tool_output_artifacts",
        "web_source_artifacts",
        "mcp_result_artifacts",
        "managed_mutation_phases",
        "mutation_blob_refs",
        "managed_mutations",
        "checkpoint_workspace_bindings",
        "checkpoints",
        "background_research_tasks",
        "background_process_tasks",
        "background_coding_tasks",
        "background_coding_roots",
        "follow_up_queue",
        "session_input_drafts",
        "session_input_materials",
        "session_recovery_edits",
        "recovered_inputs",
        "runtime_projection",
        "execution_events",
        "semantic_ledger",
        "workspace_root_bindings",
        "runtime_commands",
        "runtime_sessions",
    ] {
        let sql = format!("DELETE FROM {table} WHERE session_id = ?1");
        for session in sessions {
            connection
                .execute(&sql, [session.as_str()])
                .map_err(map_sqlite)?;
        }
    }
    Ok(())
}

fn remove_unreferenced_cas_catalog_rows(
    connection: &Connection,
    candidates: &[DeleteCasCandidate],
) -> Result<(), SqliteJournalError> {
    for candidate in candidates {
        connection
            .execute(
                "DELETE FROM cas_blobs WHERE digest_algorithm = 'sha256' AND digest = ?1",
                [&candidate.digest],
            )
            .map_err(map_sqlite)?;
    }
    Ok(())
}

fn load_pending_delete(
    connection: &Connection,
) -> Result<Option<PendingSessionDelete>, SqliteJournalError> {
    let row = connection.query_row(
        "SELECT operation_id, database_id, deleted_sessions_json, child_candidates_json, coding_roots_json, cas_candidates_json
         FROM pending_session_delete WHERE singleton = 1",
        [],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?, row.get::<_, String>(4)?, row.get::<_, String>(5)?)),
    ).optional().map_err(map_sqlite)?;
    let Some((operation_id, database_id, sessions, children, coding_roots, cas)) = row else {
        return Ok(None);
    };
    Sha256Digest::from_lower_hex(&database_id)
        .map_err(|_| corrupt("pending delete database identity is invalid"))?;
    if database_storage_identity(connection)? != database_id {
        return Err(SqliteJournalError::SessionDeleteOperationMismatch);
    }
    let pending = PendingSessionDelete {
        operation_id,
        database_id,
        deleted_sessions: serde_json::from_str(&sessions).map_err(codec_error)?,
        child_candidates: serde_json::from_str(&children).map_err(codec_error)?,
        coding_roots: serde_json::from_str(&coding_roots).map_err(codec_error)?,
        cas_candidates: serde_json::from_str(&cas).map_err(codec_error)?,
    };
    validate_pending_record(&pending)?;
    Ok(Some(pending))
}

pub(super) fn validate_pending_delete(connection: &Connection) -> Result<(), SqliteJournalError> {
    let _ = load_pending_delete(connection)?;
    Ok(())
}

fn validate_pending_record(pending: &PendingSessionDelete) -> Result<(), SqliteJournalError> {
    if pending.operation_id.is_empty() {
        return Err(corrupt("pending deletion operation ID is empty"));
    }
    let mut sessions = HashSet::new();
    if pending
        .deleted_sessions
        .iter()
        .any(|id| !sessions.insert(id.clone()))
    {
        return Err(corrupt("pending deletion contains duplicate Session IDs"));
    }
    let mut children = HashSet::new();
    for child in &pending.child_candidates {
        validate_child_id(child.kind, &child.id)?;
        if !children.insert((child.kind, child.id.clone())) {
            return Err(corrupt("pending deletion contains duplicate child IDs"));
        }
        if child.database_id.is_some() != child.cas_store_id.is_some()
            && !child.cas_candidates.is_empty()
        {
            return Err(corrupt(
                "pending child CAS candidates are missing a bound identity",
            ));
        }
        if let Some(database_id) = &child.database_id {
            Sha256Digest::from_lower_hex(database_id)
                .map_err(|_| corrupt("pending child database identity is invalid"))?;
        }
        if let Some(store_id) = &child.cas_store_id {
            Sha256Digest::from_lower_hex(store_id)
                .map_err(|_| corrupt("pending child CAS identity is invalid"))?;
        }
        if let Some(root) = &child.coding_root {
            super::coding_tasks::validate_root(&root.root.spec)
                .map_err(|error| corrupt(error.to_string()))?;
            if child.kind != DeleteChildKind::Coding
                || child.id.as_str() != root.root.spec.child_session_id.as_str()
                || !sessions.contains(&root.parent_session_id)
                || root
                    .retained_reason
                    .as_ref()
                    .is_some_and(|reason| reason.trim().is_empty() || reason.len() > 8192)
            {
                return Err(corrupt("pending child coding root binding is invalid"));
            }
        }
        validate_cas_candidates(&child.cas_candidates)?;
    }
    let mut coding_roots = HashSet::new();
    for candidate in &pending.coding_roots {
        super::coding_tasks::validate_root(&candidate.root.spec)
            .map_err(|error| corrupt(error.to_string()))?;
        if !sessions.contains(&candidate.parent_session_id)
            || !coding_roots.insert((
                candidate.parent_session_id.clone(),
                candidate.root.spec.child_session_id.clone(),
            ))
            || candidate
                .retained_reason
                .as_ref()
                .is_some_and(|reason| reason.trim().is_empty() || reason.len() > 8192)
        {
            return Err(corrupt(
                "pending coding root candidate is invalid or duplicated",
            ));
        }
    }
    validate_cas_candidates(&pending.cas_candidates)
}

fn validate_cas_candidates(candidates: &[DeleteCasCandidate]) -> Result<(), SqliteJournalError> {
    let mut seen = HashSet::new();
    for candidate in candidates {
        Sha256Digest::from_lower_hex(&candidate.digest)
            .map_err(|_| corrupt("pending CAS digest is invalid"))?;
        if !seen.insert(candidate.digest.clone()) {
            return Err(corrupt("pending CAS candidates are invalid or duplicated"));
        }
    }
    Ok(())
}

fn store_pending_delete(
    connection: &Connection,
    pending: &PendingSessionDelete,
) -> Result<(), SqliteJournalError> {
    validate_pending_record(pending)?;
    connection.execute(
        "UPDATE pending_session_delete SET deleted_sessions_json = ?1, child_candidates_json = ?2, coding_roots_json = ?3, cas_candidates_json = ?4
         WHERE singleton = 1 AND operation_id = ?5 AND database_id = ?6",
        params![
            serde_json::to_string(&pending.deleted_sessions).map_err(codec_error)?,
            serde_json::to_string(&pending.child_candidates).map_err(codec_error)?,
            serde_json::to_string(&pending.coding_roots).map_err(codec_error)?,
            serde_json::to_string(&pending.cas_candidates).map_err(codec_error)?,
            pending.operation_id,
            pending.database_id,
        ],
    ).map_err(map_sqlite)?;
    Ok(())
}
