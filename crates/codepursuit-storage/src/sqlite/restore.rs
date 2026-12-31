use super::*;
use codepursuit_core::PlatformFileIdentityV1;

impl SqliteRuntimeJournal {
    /// Check saved directory identities before creating a restore destination.
    /// Multiple Sessions can have the same binding.
    pub fn restore_workspace_identities(
        database: &Path,
    ) -> Result<Vec<PlatformFileIdentityV1>, SqliteJournalError> {
        let connection = research_result::open_research_database(database)?;
        validate_database_contract(&connection)?;
        let mut statement = connection
            .prepare("SELECT DISTINCT root_identity FROM workspace_root_bindings")
            .map_err(map_sqlite)?;
        let rows = statement
            .query_map([], |row| row.get::<_, Vec<u8>>(0))
            .map_err(map_sqlite)?;
        rows.map(|row| {
            PlatformFileIdentityV1::new(row.map_err(map_sqlite)?)
                .map_err(|e| corrupt(e.to_string()))
        })
        .collect()
    }

    pub fn restore_coding_directories(
        database: &Path,
    ) -> Result<Vec<BackgroundCodingFileIdentity>, SqliteJournalError> {
        let connection = research_result::open_research_database(database)?;
        let mut statement = connection
            .prepare(
                "SELECT owner_container_identity_json FROM background_coding_roots
             UNION SELECT root_identity_json FROM background_coding_roots",
            )
            .map_err(map_sqlite)?;
        let mut identities = Vec::new();
        let mut rows = statement.query([]).map_err(map_sqlite)?;
        while let Some(row) = rows.next().map_err(map_sqlite)? {
            let raw: String = row.get(0).map_err(map_sqlite)?;
            identities.push(serde_json::from_str(&raw).map_err(|e| corrupt(e.to_string()))?);
        }
        if let Some(pending) = Self::pending_session_delete(database)? {
            for root in pending.coding_roots.into_iter().chain(
                pending
                    .child_candidates
                    .into_iter()
                    .filter_map(|c| c.coding_root),
            ) {
                identities.push(root.root.spec.owner_container_identity);
                identities.push(root.root.spec.root_identity);
            }
        }
        Ok(identities)
    }

    /// In a private restore image, branch a stable conversation with new
    /// directory identities. The checkpoint still belongs to the original
    /// Session. No original bindings, task grants or pending inputs move.
    pub fn fork_for_restore(
        &mut self,
        session: SessionId,
        workspaces: &[WorkspaceRootBindingV1],
        configuration_snapshot: &str,
    ) -> Result<(), SqliteJournalError> {
        let checkpoint_id = CheckpointId::new(format!("restore:{}", session.as_str()))
            .map_err(|e| corrupt(e.to_string()))?;
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sqlite)?;
        let checkpoint = capture_checkpoint(
            &transaction,
            &self.session_id,
            &self.projection,
            self.ledger.len() as u64,
            checkpoint_id,
            CheckpointPurpose::Fork,
            self.projection.revision(),
        )?;
        if checkpoint.workspaces().len() != workspaces.len()
            || !checkpoint.workspaces().iter().all(|old| {
                workspaces
                    .iter()
                    .any(|new| old.workspace_id() == new.workspace_id())
            })
        {
            return Err(SqliteJournalError::WorkspaceRootBindingMismatch);
        }
        let descriptor = checkpoint
            .descriptor()
            .clone()
            .with_configuration_snapshot(configuration_snapshot)
            .map_err(|error| SqliteJournalError::Codec {
                detail: error.to_string(),
            })?;
        insert_checkpoint(&transaction, &checkpoint)?;
        if !insert_bound_child(&transaction, &checkpoint, &session, &descriptor, workspaces)? {
            return Err(SqliteJournalError::SessionAlreadyExists {
                session_id: session,
            });
        }
        transaction.commit().map_err(map_sqlite)
    }
}
