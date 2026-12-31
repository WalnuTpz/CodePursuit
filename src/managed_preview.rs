use codepursuit_core::{
    CasBlobReferenceV1, CasSensitivity, ExpectedWorkspaceBaseV1, ManagedMutationOperation,
    ToolProposal,
};
use codepursuit_protocol::WorkspaceId;
use codepursuit_storage::PrepareMutationRequest;
use serde::{Deserialize, Serialize};

// This is only an early rejection for content that cannot fit even in the
// existing 128 KiB JSONL reply. The interface checks the complete serialized
// reply, including escaping and metadata, before it writes anything.
const MAX_PREVIEW_CONTENT_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ManagedPreviewStatus {
    Text,
    Move,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ManagedPreviewMetadata {
    pub(crate) exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) media_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sensitivity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) permissions: Option<u32>,
}

impl ManagedPreviewMetadata {
    fn absent() -> Self {
        Self {
            exists: false,
            digest: None,
            size_bytes: None,
            media_type: None,
            sensitivity: None,
            permissions: None,
        }
    }

    fn from_blob(blob: &CasBlobReferenceV1, permissions: Option<u32>) -> Self {
        Self {
            exists: true,
            digest: Some(blob.digest().to_lower_hex()),
            size_bytes: Some(blob.size_bytes()),
            media_type: Some(blob.media_type().to_owned()),
            sensitivity: Some(blob.sensitivity().as_str().to_owned()),
            permissions,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ManagedPreview {
    pub(crate) status: ManagedPreviewStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) workspace_id: Option<WorkspaceId>,
    pub(crate) operation: String,
    pub(crate) path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) destination: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) base: Option<ManagedPreviewMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) proposed: Option<ManagedPreviewMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) before_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) after_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

impl ManagedPreview {
    pub(crate) fn from_request(proposal: &ToolProposal, request: &PrepareMutationRequest) -> Self {
        let record = request.record();
        let operation = operation_label(proposal.name(), record.operation());
        let path = record.relative_target().as_str().to_owned();
        let destination = record
            .move_destination()
            .map(|destination| destination.as_str().to_owned());
        let base = Some(match record.expected_base() {
            ExpectedWorkspaceBaseV1::Absent => ManagedPreviewMetadata::absent(),
            ExpectedWorkspaceBaseV1::Existing { identity, content } => {
                ManagedPreviewMetadata::from_blob(
                    content,
                    codepursuit_platform::ManagedWorkspace::ordinary_permissions_from_identity(
                        identity,
                    ),
                )
            }
        });
        let proposed_permissions = record.proposed_permissions().or_else(|| {
            match (record.operation(), record.expected_base()) {
                (ManagedMutationOperation::Create, _) => Some(0o600),
                (
                    ManagedMutationOperation::Replace,
                    ExpectedWorkspaceBaseV1::Existing { identity, .. },
                ) => codepursuit_platform::ManagedWorkspace::ordinary_permissions_from_identity(
                    identity,
                ),
                _ => None,
            }
        });
        let proposed = record
            .proposed()
            .map(|blob| ManagedPreviewMetadata::from_blob(blob, proposed_permissions))
            .or_else(|| {
                (record.operation() == ManagedMutationOperation::Move)
                    .then(|| base.clone())
                    .flatten()
            });

        if record.operation() == ManagedMutationOperation::Move {
            return Self {
                status: ManagedPreviewStatus::Move,
                workspace_id: Some(record.workspace_id().clone()),
                operation,
                path,
                destination,
                base,
                proposed,
                before_text: None,
                after_text: None,
                reason: None,
            };
        }

        let before = request
            .backup()
            .map(|blob| blob.bytes())
            .unwrap_or_default();
        let after = request
            .proposed()
            .map(|blob| blob.bytes())
            .unwrap_or_default();
        let size = before.len().saturating_add(after.len());
        let reason =
            if metadata_is_sensitive(base.as_ref()) || metadata_is_sensitive(proposed.as_ref()) {
                Some("sensitive")
            } else if size > MAX_PREVIEW_CONTENT_BYTES {
                Some("too_large")
            } else if text_content(before).is_none() || text_content(after).is_none() {
                Some("binary")
            } else {
                None
            };

        if let Some(reason) = reason {
            return Self {
                status: ManagedPreviewStatus::Unavailable,
                workspace_id: Some(record.workspace_id().clone()),
                operation,
                path,
                destination,
                base,
                proposed,
                before_text: None,
                after_text: None,
                reason: Some(reason.to_owned()),
            };
        }

        Self {
            status: ManagedPreviewStatus::Text,
            workspace_id: Some(record.workspace_id().clone()),
            operation,
            path,
            destination,
            base,
            proposed,
            before_text: Some(text_content(before).expect("text checked above").to_owned()),
            after_text: Some(text_content(after).expect("text checked above").to_owned()),
            reason: None,
        }
    }

    pub(crate) fn base_changed(proposal: &ToolProposal) -> Option<Self> {
        Self::unavailable(proposal, "base_changed")
    }

    pub(crate) fn binary(proposal: &ToolProposal) -> Option<Self> {
        Self::unavailable(proposal, "binary")
    }

    pub(crate) fn too_large(proposal: &ToolProposal) -> Option<Self> {
        Self::unavailable(proposal, "too_large")
    }

    fn unavailable(proposal: &ToolProposal, reason: &str) -> Option<Self> {
        let summary = proposal_path_summary(proposal)?;
        Some(Self {
            status: ManagedPreviewStatus::Unavailable,
            workspace_id: None,
            operation: summary.operation,
            path: summary.path,
            destination: summary.destination,
            base: None,
            proposed: None,
            before_text: None,
            after_text: None,
            reason: Some(reason.to_owned()),
        })
    }
}

fn metadata_is_sensitive(metadata: Option<&ManagedPreviewMetadata>) -> bool {
    metadata.and_then(|metadata| metadata.sensitivity.as_deref())
        == Some(CasSensitivity::Sensitive.as_str())
}

fn text_content(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    (!text.chars().any(|character| {
        character == '\0' || (character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
    }))
    .then_some(text)
}

fn operation_label(proposal_name: &str, planned: ManagedMutationOperation) -> String {
    match proposal_name {
        crate::tools::WORKSPACE_PATCH_OPERATION => "patch".to_owned(),
        crate::tools::WORKSPACE_DELETE_OPERATION => "delete".to_owned(),
        crate::tools::WORKSPACE_MOVE_OPERATION => "move".to_owned(),
        crate::tools::WORKSPACE_WRITE_OPERATION => match planned {
            ManagedMutationOperation::Create => "create".to_owned(),
            ManagedMutationOperation::Replace => "replace".to_owned(),
            ManagedMutationOperation::Delete => "delete".to_owned(),
            ManagedMutationOperation::Move => "move".to_owned(),
        },
        _ => planned.as_str().to_owned(),
    }
}

#[derive(Deserialize)]
struct ProposalPathSummary {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    destination: Option<String>,
    #[serde(default)]
    read_version: Option<String>,
}

struct PathSummary {
    operation: String,
    path: String,
    destination: Option<String>,
}

fn proposal_path_summary(proposal: &ToolProposal) -> Option<PathSummary> {
    let wire: ProposalPathSummary = serde_json::from_str(proposal.finalized_arguments()).ok()?;
    let (operation, path, destination) = match proposal.name() {
        crate::tools::WORKSPACE_WRITE_OPERATION => (
            if wire.read_version.is_some() {
                "replace"
            } else {
                "create"
            },
            wire.path?,
            None,
        ),
        crate::coding_child::CODING_INTEGRATE_OPERATION => ("integrate", wire.path?, None),
        crate::tools::WORKSPACE_PATCH_OPERATION => ("patch", wire.path?, None),
        crate::tools::WORKSPACE_DELETE_OPERATION => ("delete", wire.path?, None),
        crate::tools::WORKSPACE_MOVE_OPERATION => ("move", wire.source?, wire.destination),
        _ => return None,
    };
    Some(PathSummary {
        operation: operation.to_owned(),
        path,
        destination,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{
        BuiltinToolPlanner, WORKSPACE_DELETE_OPERATION, WORKSPACE_MOVE_OPERATION,
        WORKSPACE_PATCH_OPERATION, WORKSPACE_WRITE_OPERATION, managed_mutation_request,
    };
    use codepursuit_core::{
        EffectRecovery, ExpectedWorkspaceBaseV1, PlannedEffect, PlatformFileIdentityV1,
        Sha256Digest, ToolIntent, ToolIntentBindingV1, ToolPrincipal, ToolPrincipalKind,
        WorkspaceRelativePathV1,
    };
    use codepursuit_platform::{ManagedWorkspace, WorkspaceLineWindow};
    use codepursuit_protocol::{
        EffectId, ModelAttemptId, SessionId, ToolCallId, TurnId, WorkspaceId, WorkspaceMutationId,
    };
    use codepursuit_storage::{MutationBlobInput, PrepareMutationRequest};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn workspace_fixture(label: &str) -> (std::path::PathBuf, ManagedWorkspace) {
        let root = std::env::temp_dir().join(format!(
            "codepursuit-managed-preview-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let workspace = ManagedWorkspace::open(
            &root,
            WorkspaceId::new(format!("preview-{label}-workspace")).unwrap(),
        )
        .unwrap();
        (root, workspace)
    }

    fn real_request(
        workspace: &ManagedWorkspace,
        label: &str,
        operation: &str,
        arguments: &str,
    ) -> (ToolProposal, ToolIntent, PrepareMutationRequest) {
        let attempt_id = ModelAttemptId::new(format!("preview-{label}-attempt")).unwrap();
        let call_id = ToolCallId::new(format!("preview-{label}-call")).unwrap();
        let intent = BuiltinToolPlanner::new(workspace)
            .plan_intent(&attempt_id, call_id.clone(), operation, arguments)
            .unwrap();
        let proposal = ToolProposal::new(call_id, operation, arguments).unwrap();
        let session_id = SessionId::new(format!("preview-{label}-session")).unwrap();
        let turn_id = TurnId::new(format!("preview-{label}-turn")).unwrap();
        let (_, request) = managed_mutation_request(
            workspace,
            &session_id,
            &turn_id,
            &attempt_id,
            &proposal,
            &intent,
        )
        .unwrap();
        (proposal, intent, request)
    }

    fn read_version(workspace: &ManagedWorkspace, path: &str) -> String {
        let target = WorkspaceRelativePathV1::new(path).unwrap();
        let (ExpectedWorkspaceBaseV1::Existing { identity, content }, _) =
            workspace.snapshot_mutation_base(&target).unwrap()
        else {
            panic!("read-version fixture exists");
        };
        WorkspaceLineWindow::read_version_for_snapshot(
            workspace.binding(),
            &target,
            &identity,
            content.digest(),
        )
    }

    fn sensitive_request() -> PrepareMutationRequest {
        let workspace_id = WorkspaceId::new("preview-sensitive-workspace").unwrap();
        let call_id = ToolCallId::new("preview-sensitive-call").unwrap();
        let effect_id = EffectId::new("preview-sensitive-effect").unwrap();
        let principal =
            ToolPrincipal::new(ToolPrincipalKind::Builtin, "builtin", workspace_id.clone())
                .unwrap();
        let intent = ToolIntent::new(
            call_id.clone(),
            principal,
            "workspace.managed_mutation.v1",
            "preview-sensitive-intent",
            vec!["workspace:preview-sensitive-workspace:note.txt:managed-write".to_owned()],
            Vec::new(),
            vec![PlannedEffect::new(
                effect_id.clone(),
                EffectRecovery::ManualRecovery,
            )],
        )
        .unwrap();
        let backup = MutationBlobInput::new(
            b"private".to_vec(),
            "application/octet-stream",
            CasSensitivity::Sensitive,
        )
        .unwrap();
        let proposed = MutationBlobInput::new(
            b"replacement".to_vec(),
            "text/plain; charset=utf-8",
            CasSensitivity::Sensitive,
        )
        .unwrap();
        PrepareMutationRequest::new(
            WorkspaceMutationId::new("preview-sensitive-mutation").unwrap(),
            workspace_id,
            WorkspaceRelativePathV1::new("note.txt").unwrap(),
            ManagedMutationOperation::Replace,
            ExpectedWorkspaceBaseV1::Existing {
                identity: PlatformFileIdentityV1::new(b"preview-sensitive-identity".to_vec())
                    .unwrap(),
                content: backup.reference(),
            },
            Some(proposed),
            Some(backup),
            ToolIntentBindingV1::new(
                SessionId::new("preview-sensitive-session").unwrap(),
                TurnId::new("preview-sensitive-turn").unwrap(),
                ModelAttemptId::new("preview-sensitive-attempt").unwrap(),
                call_id,
                intent.digest().clone(),
                effect_id,
            ),
        )
        .unwrap()
    }

    #[test]
    fn exact_patch_preview_uses_the_real_planner_and_contains_full_file() {
        let (root, workspace) = workspace_fixture("patch");
        let before = "alpha\nfind this marker\nomega\n";
        std::fs::write(root.join("note.txt"), before).unwrap();
        let arguments = r#"{"schema_version":1,"path":"note.txt","edits":[{"old_text":"find this marker","new_text":"replace this marker"}]}"#;
        let (proposal, _, request) =
            real_request(&workspace, "patch", WORKSPACE_PATCH_OPERATION, arguments);
        let preview = ManagedPreview::from_request(&proposal, &request);

        assert_eq!(preview.status, ManagedPreviewStatus::Text);
        assert_eq!(preview.operation, "patch");
        assert_eq!(preview.path, "note.txt");
        assert_eq!(preview.before_text.as_deref(), Some(before));
        assert_eq!(
            preview.after_text.as_deref(),
            Some("alpha\nreplace this marker\nomega\n")
        );
        assert_eq!(
            preview.base.as_ref().unwrap().size_bytes,
            Some(before.len() as u64)
        );
        assert_eq!(
            std::fs::read_to_string(root.join("note.txt")).unwrap(),
            before,
            "planning and preview leave the Workspace file untouched"
        );

        drop(workspace);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pending_write_keeps_the_effect_bound_to_its_approval() {
        let (root, workspace) = workspace_fixture("pending-write");
        let (proposal, planned, request) = real_request(
            &workspace,
            "pending-write",
            WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"first.txt","content":"one\n"}"#,
        );
        let binding = request.record().tool_intent();
        let saved_id = EffectId::new(format!(
            "builtin-effect:{}",
            binding.tool_call_id().as_str()
        ))
        .unwrap();
        assert_ne!(planned.effect().effect_id(), &saved_id);
        let rebuild = |effect_id| {
            let saved = ToolIntent::new(
                planned.tool_call_id().clone(),
                planned.principal().clone(),
                planned.normalized_operation(),
                planned.normalized_arguments(),
                planned.resources().to_vec(),
                Vec::new(),
                vec![PlannedEffect::new(
                    effect_id,
                    EffectRecovery::ManualRecovery,
                )],
            )
            .unwrap();
            managed_mutation_request(
                &workspace,
                binding.session_id(),
                binding.turn_id(),
                binding.attempt_id(),
                &proposal,
                &saved,
            )
        };
        let (_, pending) = rebuild(saved_id.clone()).unwrap();
        assert_eq!(pending.record().tool_intent().effect_id(), &saved_id);
        assert!(matches!(
            rebuild(EffectId::new("builtin-effect:other").unwrap()),
            Err(crate::tools::BuiltinToolError::IntentMismatch)
        ));
        assert!(!root.join("first.txt").exists());
        drop(workspace);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn changed_patch_base_returns_stale_without_rebased_content() {
        let (root, workspace) = workspace_fixture("stale");
        std::fs::write(root.join("note.txt"), "alpha\nfind marker\nomega\n").unwrap();
        let arguments = r#"{"schema_version":1,"path":"note.txt","edits":[{"old_text":"find marker","new_text":"replace marker"}]}"#;
        let (proposal, intent, _) =
            real_request(&workspace, "stale", WORKSPACE_PATCH_OPERATION, arguments);
        std::fs::write(root.join("note.txt"), "user edit\nfind marker\nomega\n").unwrap();
        let attempt_id = ModelAttemptId::new("preview-stale-attempt").unwrap();
        let error = managed_mutation_request(
            &workspace,
            &SessionId::new("preview-stale-session").unwrap(),
            &TurnId::new("preview-stale-turn").unwrap(),
            &attempt_id,
            &proposal,
            &intent,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            crate::tools::BuiltinToolError::ManagedBaseChanged
        ));

        let stale = ManagedPreview::base_changed(&proposal).unwrap();
        assert_eq!(stale.status, ManagedPreviewStatus::Unavailable);
        assert_eq!(stale.operation, "patch");
        assert_eq!(stale.path, "note.txt");
        assert_eq!(stale.reason.as_deref(), Some("base_changed"));
        assert!(stale.base.is_none());
        assert!(stale.proposed.is_none());
        assert!(stale.before_text.is_none());
        assert!(stale.after_text.is_none());
        assert_eq!(
            std::fs::read_to_string(root.join("note.txt")).unwrap(),
            "user edit\nfind marker\nomega\n",
            "stale preview does not change or rebase the file"
        );

        drop(workspace);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn create_delete_and_move_previews_match_real_planner_requests() {
        let (root, workspace) = workspace_fixture("operations");

        let create_arguments = r#"{"schema_version":1,"path":"created.txt","content":"created\n"}"#;
        let (create_proposal, _, create_request) = real_request(
            &workspace,
            "create",
            WORKSPACE_WRITE_OPERATION,
            create_arguments,
        );
        let create = ManagedPreview::from_request(&create_proposal, &create_request);
        assert_eq!(create.operation, "create");
        assert!(!create.base.as_ref().unwrap().exists);
        assert_eq!(create.after_text.as_deref(), Some("created\n"));
        assert_eq!(create.before_text.as_deref(), Some(""));
        assert_eq!(create.proposed.as_ref().unwrap().permissions, Some(0o600));

        std::fs::write(root.join("delete.txt"), "remove me\n").unwrap();
        let delete_arguments = serde_json::json!({
            "schema_version": 1,
            "path": "delete.txt",
            "read_version": read_version(&workspace, "delete.txt"),
        })
        .to_string();
        let (delete_proposal, _, delete_request) = real_request(
            &workspace,
            "delete",
            WORKSPACE_DELETE_OPERATION,
            &delete_arguments,
        );
        let delete = ManagedPreview::from_request(&delete_proposal, &delete_request);
        assert_eq!(delete.operation, "delete");
        assert_eq!(delete.before_text.as_deref(), Some("remove me\n"));
        assert_eq!(delete.after_text.as_deref(), Some(""));

        std::fs::write(root.join("move.txt"), "move me\n").unwrap();
        let move_arguments = serde_json::json!({
            "schema_version": 1,
            "source": "move.txt",
            "destination": "moved.txt",
            "read_version": read_version(&workspace, "move.txt"),
        })
        .to_string();
        let (move_proposal, _, move_request) = real_request(
            &workspace,
            "move",
            WORKSPACE_MOVE_OPERATION,
            &move_arguments,
        );
        let movement = ManagedPreview::from_request(&move_proposal, &move_request);
        assert_eq!(movement.status, ManagedPreviewStatus::Move);
        assert_eq!(movement.operation, "move");
        assert_eq!(movement.path, "move.txt");
        assert_eq!(movement.destination.as_deref(), Some("moved.txt"));
        assert_eq!(
            movement.proposed.as_ref().unwrap().permissions,
            movement.base.as_ref().unwrap().permissions,
            "the move summary preserves ordinary source permissions"
        );
        assert!(movement.before_text.is_none());
        assert!(movement.after_text.is_none());
        assert!(!root.join("moved.txt").exists());

        drop(workspace);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn binary_sensitive_and_over_limit_content_is_unavailable() {
        let (root, workspace) = workspace_fixture("unavailable");
        std::fs::write(root.join("binary.bin"), b"\x89PNG\r\n\x1a\n").unwrap();
        let binary_arguments = serde_json::json!({
            "schema_version": 1,
            "path": "binary.bin",
            "content": "replacement",
            "read_version": read_version(&workspace, "binary.bin"),
        })
        .to_string();
        let (binary_proposal, _, binary_request) = real_request(
            &workspace,
            "binary",
            WORKSPACE_WRITE_OPERATION,
            &binary_arguments,
        );
        let binary = ManagedPreview::from_request(&binary_proposal, &binary_request);
        assert_eq!(binary.status, ManagedPreviewStatus::Unavailable);
        assert_eq!(binary.reason.as_deref(), Some("binary"));
        assert!(binary.before_text.is_none());
        assert!(binary.after_text.is_none());

        let large_before = format!("{}\nunique marker\n", "x".repeat(70 * 1024));
        std::fs::write(root.join("large.txt"), &large_before).unwrap();
        let large_arguments = serde_json::json!({
            "schema_version": 1,
            "path": "large.txt",
            "edits": [{"old_text": "unique marker", "new_text": "changed marker"}],
        })
        .to_string();
        let (large_proposal, _, large_request) = real_request(
            &workspace,
            "large",
            WORKSPACE_PATCH_OPERATION,
            &large_arguments,
        );
        assert!(large_arguments.len() < 64 * 1024);
        assert!(
            large_request.backup().unwrap().bytes().len()
                + large_request.proposed().unwrap().bytes().len()
                > MAX_PREVIEW_CONTENT_BYTES
        );
        let large = ManagedPreview::from_request(&large_proposal, &large_request);
        assert_eq!(large.reason.as_deref(), Some("too_large"));
        assert!(large.after_text.is_none());
        assert_eq!(
            std::fs::read(root.join("large.txt")).unwrap(),
            large_before.as_bytes()
        );

        let sensitive_proposal = ToolProposal::new(
            ToolCallId::new("preview-sensitive-call").unwrap(),
            WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"note.txt","content":"replacement"}"#,
        )
        .unwrap();
        let sensitive = ManagedPreview::from_request(&sensitive_proposal, &sensitive_request());
        assert_eq!(sensitive.reason.as_deref(), Some("sensitive"));
        assert!(sensitive.before_text.is_none());
        assert!(sensitive.after_text.is_none());

        drop(workspace);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn b161_sensitive_preview_preserves_the_prepared_workspace_id() {
        let request = sensitive_request();
        let proposal = ToolProposal::new(
            ToolCallId::new("preview-sensitive-call").unwrap(),
            WORKSPACE_WRITE_OPERATION,
            r#"{"schema_version":1,"path":"note.txt","content":"replacement"}"#,
        )
        .unwrap();
        let preview = ManagedPreview::from_request(&proposal, &request);
        let wire = serde_json::to_value(preview).unwrap();

        assert_eq!(wire["status"], "unavailable");
        assert_eq!(wire["reason"], "sensitive");
        assert!(wire.get("before_text").is_none());
        assert!(wire.get("after_text").is_none());
        assert_eq!(
            wire["workspace_id"],
            request.record().workspace_id().as_str()
        );
    }

    #[test]
    fn metadata_keeps_digest_and_size_without_copying_content() {
        let digest = Sha256Digest::from_bytes([7; 32]);
        let metadata =
            CasBlobReferenceV1::new(digest.clone(), 9, "text/plain", CasSensitivity::Workspace)
                .unwrap();
        let preview = ManagedPreviewMetadata::from_blob(&metadata, Some(0o640));
        assert_eq!(
            preview.digest.as_deref(),
            Some(digest.to_lower_hex().as_str())
        );
        assert_eq!(preview.size_bytes, Some(9));
        assert_eq!(preview.sensitivity.as_deref(), Some("workspace"));
        assert_eq!(preview.permissions, Some(0o640));
    }
}
