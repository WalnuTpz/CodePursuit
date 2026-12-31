use crate::cas::{BlobRole, CasPublishStage, MutationBlobInput};
use codepursuit_core::{
    ExpectedWorkspaceBaseV1, InvalidManagedMutation, ManagedMutationOperation,
    ManagedMutationRecordV1, ManagedMutationStatus, ToolIntentBindingV1, WorkspaceRelativePathV1,
};
use codepursuit_protocol::{WorkspaceId, WorkspaceMutationId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareMutationRequest {
    record: ManagedMutationRecordV1,
    proposed: Option<MutationBlobInput>,
    backup: Option<MutationBlobInput>,
}

impl PrepareMutationRequest {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mutation_id: WorkspaceMutationId,
        workspace_id: WorkspaceId,
        relative_target: WorkspaceRelativePathV1,
        operation: ManagedMutationOperation,
        expected_base: ExpectedWorkspaceBaseV1,
        proposed: Option<MutationBlobInput>,
        backup: Option<MutationBlobInput>,
        tool_intent: ToolIntentBindingV1,
    ) -> Result<Self, InvalidManagedMutation> {
        let proposed_reference = proposed.as_ref().map(MutationBlobInput::reference);
        let backup_reference = backup.as_ref().map(MutationBlobInput::reference);
        let record = ManagedMutationRecordV1::new(
            mutation_id,
            workspace_id,
            relative_target,
            operation,
            expected_base,
            proposed_reference,
            backup_reference,
            tool_intent,
        )?;
        Ok(Self {
            record,
            proposed,
            backup,
        })
    }

    pub fn new_move(
        mutation_id: WorkspaceMutationId,
        workspace_id: WorkspaceId,
        source: WorkspaceRelativePathV1,
        destination: WorkspaceRelativePathV1,
        expected_base: ExpectedWorkspaceBaseV1,
        backup: MutationBlobInput,
        tool_intent: ToolIntentBindingV1,
    ) -> Result<Self, InvalidManagedMutation> {
        let record = ManagedMutationRecordV1::new_move(
            mutation_id,
            workspace_id,
            source,
            destination,
            expected_base,
            backup.reference(),
            tool_intent,
        )?;
        Ok(Self {
            record,
            proposed: None,
            backup: Some(backup),
        })
    }

    pub fn record(&self) -> &ManagedMutationRecordV1 {
        &self.record
    }

    pub fn with_proposed_permissions(
        mut self,
        permissions: u32,
    ) -> Result<Self, InvalidManagedMutation> {
        self.record = self.record.with_proposed_permissions(permissions)?;
        Ok(self)
    }

    pub fn proposed(&self) -> Option<&MutationBlobInput> {
        self.proposed.as_ref()
    }

    pub fn backup(&self) -> Option<&MutationBlobInput> {
        self.backup.as_ref()
    }

    pub(crate) fn blobs(&self) -> impl Iterator<Item = (BlobRole, &MutationBlobInput)> {
        self.proposed
            .iter()
            .map(|blob| (BlobRole::Proposed, blob))
            .chain(self.backup.iter().map(|blob| (BlobRole::Backup, blob)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareMutationOutcome {
    Prepared(ManagedMutationRecordV1),
    AlreadyPrepared(ManagedMutationRecordV1),
}

impl PrepareMutationOutcome {
    pub fn record(&self) -> &ManagedMutationRecordV1 {
        match self {
            Self::Prepared(record) | Self::AlreadyPrepared(record) => record,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationPrepareStage {
    Cas(CasPublishStage),
    DatabaseTransactionStarted,
    BeforeDatabaseCommit,
    AfterDatabaseCommitBeforeAcknowledge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMutation {
    pub mutation_id: WorkspaceMutationId,
    pub workspace_id: WorkspaceId,
    pub relative_target: WorkspaceRelativePathV1,
    pub move_destination: Option<WorkspaceRelativePathV1>,
    pub operation: ManagedMutationOperation,
    pub status: ManagedMutationStatus,
    pub settlement: Option<codepursuit_core::ManagedMutationSettlement>,
    pub root_binding: Option<codepursuit_core::WorkspaceRootBindingV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OrphanBlob {
    pub digest_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PendingBlob {
    pub entry_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct UnknownCasEntry {
    pub entry_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StartupRecoveryReport {
    pub pending_mutations: Vec<PendingMutation>,
    pub orphan_blobs: Vec<OrphanBlob>,
    pub pending_blobs: Vec<PendingBlob>,
    pub unknown_entries: Vec<UnknownCasEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cas::MutationBlobInput;
    use codepursuit_core::{CasSensitivity, PlatformFileIdentityV1};
    use codepursuit_protocol::{EffectId, ModelAttemptId, SessionId, ToolCallId, TurnId};

    #[test]
    fn move_request_keeps_the_source_beforeimage_as_its_only_cas_blob() {
        let backup = MutationBlobInput::new(
            b"before move\n".to_vec(),
            "text/plain",
            CasSensitivity::Workspace,
        )
        .unwrap();
        let expected_base = ExpectedWorkspaceBaseV1::Existing {
            identity: PlatformFileIdentityV1::new(b"move-source-identity".to_vec()).unwrap(),
            content: backup.reference(),
        };
        let request = PrepareMutationRequest::new_move(
            WorkspaceMutationId::new("storage-move-mutation").unwrap(),
            WorkspaceId::new("storage-move-workspace").unwrap(),
            WorkspaceRelativePathV1::new("src/before.rs").unwrap(),
            WorkspaceRelativePathV1::new("src/after.rs").unwrap(),
            expected_base,
            backup.clone(),
            ToolIntentBindingV1::new(
                SessionId::new("storage-move-session").unwrap(),
                TurnId::new("storage-move-turn").unwrap(),
                ModelAttemptId::new("storage-move-attempt").unwrap(),
                ToolCallId::new("storage-move-call").unwrap(),
                codepursuit_core::IntentDigest::new("storage-move-intent").unwrap(),
                EffectId::new("storage-move-effect").unwrap(),
            ),
        )
        .unwrap();

        assert_eq!(request.record().operation(), ManagedMutationOperation::Move);
        assert_eq!(request.record().relative_target().as_str(), "src/before.rs");
        assert_eq!(
            request
                .record()
                .move_destination()
                .map(WorkspaceRelativePathV1::as_str),
            Some("src/after.rs")
        );
        assert_eq!(request.proposed(), None);
        assert_eq!(request.backup(), Some(&backup));
        assert_eq!(
            request.blobs().collect::<Vec<_>>(),
            vec![(BlobRole::Backup, &backup)]
        );
        let ExpectedWorkspaceBaseV1::Existing { content, .. } = request.record().expected_base()
        else {
            panic!("Move must bind an existing source");
        };
        assert_eq!(
            content.digest(),
            request.record().backup().unwrap().digest()
        );
        assert_eq!(
            content.size_bytes(),
            request.record().backup().unwrap().size_bytes()
        );
    }
}
