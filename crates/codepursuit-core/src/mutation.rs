use crate::tool::IntentDigest;
use codepursuit_protocol::{
    EffectId, ModelAttemptId, SessionId, ToolCallId, TurnId, WorkspaceId, WorkspaceMutationId,
};
use std::error::Error;
use std::fmt;

pub const CAS_REFERENCE_SCHEMA_VERSION_V1: u16 = 1;
pub const MANAGED_MUTATION_RECORD_SCHEMA_VERSION_V1: u16 = 1;
pub const WORKSPACE_RELATIVE_PATH_VERSION_V1: u16 = 1;
pub const PLATFORM_IDENTITY_VERSION_V1: u16 = 1;
pub const MANAGED_MUTATION_OPERATION_NAME_V1: &str = "workspace.managed_mutation.v1";
pub const MAX_MANAGED_BLOB_BYTES: u64 = 64 * 1024 * 1024;

const MAX_RELATIVE_TARGET_BYTES: usize = 4096;
const MAX_RELATIVE_COMPONENTS: usize = 256;
const MAX_PLATFORM_IDENTITY_BYTES: usize = 256;
const MAX_MEDIA_TYPE_BYTES: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceRelativePathV1(String);

impl WorkspaceRelativePathV1 {
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidManagedMutation> {
        let value = value.into();
        if value.is_empty() {
            return Err(InvalidManagedMutation::EmptyRelativeTarget);
        }
        if value.len() > MAX_RELATIVE_TARGET_BYTES {
            return Err(InvalidManagedMutation::RelativeTargetTooLarge);
        }
        if value.starts_with('/') || value.contains('\\') || value.contains('\0') {
            return Err(InvalidManagedMutation::NonCanonicalRelativeTarget);
        }
        let components = value.split('/').collect::<Vec<_>>();
        if components.len() > MAX_RELATIVE_COMPONENTS {
            return Err(InvalidManagedMutation::TooManyRelativeTargetComponents);
        }
        if components
            .iter()
            .any(|component| component.is_empty() || matches!(*component, "." | ".."))
        {
            return Err(InvalidManagedMutation::NonCanonicalRelativeTarget);
        }
        if components
            .first()
            .is_some_and(|component| component.ends_with(':'))
        {
            return Err(InvalidManagedMutation::NonCanonicalRelativeTarget);
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformFileIdentityV1(Vec<u8>);

impl PlatformFileIdentityV1 {
    pub fn new(bytes: Vec<u8>) -> Result<Self, InvalidManagedMutation> {
        if bytes.is_empty() {
            return Err(InvalidManagedMutation::EmptyPlatformIdentity);
        }
        if bytes.len() > MAX_PLATFORM_IDENTITY_BYTES {
            return Err(InvalidManagedMutation::PlatformIdentityTooLarge);
        }
        Ok(Self(bytes))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRootBindingV1 {
    workspace_id: WorkspaceId,
    root_identity: PlatformFileIdentityV1,
}

impl WorkspaceRootBindingV1 {
    pub fn new(workspace_id: WorkspaceId, root_identity: PlatformFileIdentityV1) -> Self {
        Self {
            workspace_id,
            root_identity,
        }
    }

    pub fn workspace_id(&self) -> &WorkspaceId {
        &self.workspace_id
    }

    pub fn root_identity(&self) -> &PlatformFileIdentityV1 {
        &self.root_identity
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn from_lower_hex(value: &str) -> Result<Self, InvalidManagedMutation> {
        if value.len() != 64
            || value
                .as_bytes()
                .iter()
                .any(|byte| !matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(InvalidManagedMutation::InvalidSha256Digest);
        }
        let mut bytes = [0_u8; 32];
        for (index, pair) in value.as_bytes().chunks_exact(2).enumerate() {
            bytes[index] = (hex_nibble(pair[0]) << 4) | hex_nibble(pair[1]);
        }
        Ok(Self(bytes))
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_lower_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut result = String::with_capacity(64);
        for byte in self.0 {
            result.push(char::from(HEX[usize::from(byte >> 4)]));
            result.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        result
    }
}

fn hex_nibble(value: u8) -> u8 {
    match value {
        b'0'..=b'9' => value - b'0',
        b'a'..=b'f' => value - b'a' + 10,
        _ => unreachable!("validated lowercase hexadecimal digit"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasSensitivity {
    Public,
    Workspace,
    Sensitive,
}

impl CasSensitivity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Workspace => "workspace",
            Self::Sensitive => "sensitive",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasBlobReferenceV1 {
    digest: Sha256Digest,
    size_bytes: u64,
    media_type: String,
    sensitivity: CasSensitivity,
}

impl CasBlobReferenceV1 {
    pub fn new(
        digest: Sha256Digest,
        size_bytes: u64,
        media_type: impl Into<String>,
        sensitivity: CasSensitivity,
    ) -> Result<Self, InvalidManagedMutation> {
        let media_type = media_type.into();
        if media_type.is_empty()
            || media_type.len() > MAX_MEDIA_TYPE_BYTES
            || media_type.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err(InvalidManagedMutation::InvalidMediaType);
        }
        if size_bytes > MAX_MANAGED_BLOB_BYTES {
            return Err(InvalidManagedMutation::BlobTooLarge);
        }
        Ok(Self {
            digest,
            size_bytes,
            media_type,
            sensitivity,
        })
    }

    pub fn schema_version(&self) -> u16 {
        CAS_REFERENCE_SCHEMA_VERSION_V1
    }

    pub fn digest(&self) -> &Sha256Digest {
        &self.digest
    }

    pub fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    pub fn media_type(&self) -> &str {
        &self.media_type
    }

    pub fn sensitivity(&self) -> CasSensitivity {
        self.sensitivity
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpectedWorkspaceBaseV1 {
    Absent,
    Existing {
        identity: PlatformFileIdentityV1,
        content: CasBlobReferenceV1,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedMutationOperation {
    Create,
    Replace,
    Delete,
    Move,
}

impl ManagedMutationOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Replace => "replace",
            Self::Delete => "delete",
            Self::Move => "move",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolIntentBindingV1 {
    session_id: SessionId,
    turn_id: TurnId,
    attempt_id: ModelAttemptId,
    tool_call_id: ToolCallId,
    intent_digest: IntentDigest,
    effect_id: EffectId,
}

impl ToolIntentBindingV1 {
    pub fn new(
        session_id: SessionId,
        turn_id: TurnId,
        attempt_id: ModelAttemptId,
        tool_call_id: ToolCallId,
        intent_digest: IntentDigest,
        effect_id: EffectId,
    ) -> Self {
        Self {
            session_id,
            turn_id,
            attempt_id,
            tool_call_id,
            intent_digest,
            effect_id,
        }
    }

    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    pub fn turn_id(&self) -> &TurnId {
        &self.turn_id
    }

    pub fn attempt_id(&self) -> &ModelAttemptId {
        &self.attempt_id
    }

    pub fn tool_call_id(&self) -> &ToolCallId {
        &self.tool_call_id
    }

    pub fn intent_digest(&self) -> &IntentDigest {
        &self.intent_digest
    }

    pub fn effect_id(&self) -> &EffectId {
        &self.effect_id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedMutationPhase {
    Prepared,
    Applied,
    Finalized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedMutationStatus {
    Prepared,
    Applied,
    Finalized,
    Conflict,
    RecoveryRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedMutationConflictReason {
    ExpectedBaseChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedMutationRecoveryReason {
    AtomicPublicationOutcomeUnknown,
    DirectoryDurabilityUnknown,
    NamespaceChanged,
    FilesystemOutcomeUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedMutationSettlement {
    Conflict(ManagedMutationConflictReason),
    RecoveryRequired(ManagedMutationRecoveryReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedMutationRecordV1 {
    mutation_id: WorkspaceMutationId,
    workspace_id: WorkspaceId,
    relative_target: WorkspaceRelativePathV1,
    move_destination: Option<WorkspaceRelativePathV1>,
    operation: ManagedMutationOperation,
    expected_base: ExpectedWorkspaceBaseV1,
    proposed: Option<CasBlobReferenceV1>,
    proposed_permissions: Option<u32>,
    backup: Option<CasBlobReferenceV1>,
    tool_intent: ToolIntentBindingV1,
    phase: ManagedMutationPhase,
}

impl ManagedMutationRecordV1 {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mutation_id: WorkspaceMutationId,
        workspace_id: WorkspaceId,
        relative_target: WorkspaceRelativePathV1,
        operation: ManagedMutationOperation,
        expected_base: ExpectedWorkspaceBaseV1,
        proposed: Option<CasBlobReferenceV1>,
        backup: Option<CasBlobReferenceV1>,
        tool_intent: ToolIntentBindingV1,
    ) -> Result<Self, InvalidManagedMutation> {
        Self::new_with_move_destination(
            mutation_id,
            workspace_id,
            relative_target,
            operation,
            expected_base,
            proposed,
            backup,
            None,
            tool_intent,
        )
    }

    pub fn new_move(
        mutation_id: WorkspaceMutationId,
        workspace_id: WorkspaceId,
        source: WorkspaceRelativePathV1,
        destination: WorkspaceRelativePathV1,
        expected_base: ExpectedWorkspaceBaseV1,
        backup: CasBlobReferenceV1,
        tool_intent: ToolIntentBindingV1,
    ) -> Result<Self, InvalidManagedMutation> {
        Self::new_with_move_destination(
            mutation_id,
            workspace_id,
            source,
            ManagedMutationOperation::Move,
            expected_base,
            None,
            Some(backup),
            Some(destination),
            tool_intent,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_move_destination(
        mutation_id: WorkspaceMutationId,
        workspace_id: WorkspaceId,
        relative_target: WorkspaceRelativePathV1,
        operation: ManagedMutationOperation,
        expected_base: ExpectedWorkspaceBaseV1,
        proposed: Option<CasBlobReferenceV1>,
        backup: Option<CasBlobReferenceV1>,
        move_destination: Option<WorkspaceRelativePathV1>,
        tool_intent: ToolIntentBindingV1,
    ) -> Result<Self, InvalidManagedMutation> {
        let valid_destination = match (&operation, &move_destination) {
            (ManagedMutationOperation::Move, Some(destination)) => destination != &relative_target,
            (ManagedMutationOperation::Move, None) => false,
            (_, None) => true,
            (_, Some(_)) => false,
        };
        let valid_shape = match (&operation, &expected_base, &proposed, &backup) {
            (ManagedMutationOperation::Create, ExpectedWorkspaceBaseV1::Absent, Some(_), None) => {
                true
            }
            (
                ManagedMutationOperation::Replace,
                ExpectedWorkspaceBaseV1::Existing { content, .. },
                Some(_),
                Some(backup),
            ) if content.digest == backup.digest && content.size_bytes == backup.size_bytes => true,
            (
                ManagedMutationOperation::Delete,
                ExpectedWorkspaceBaseV1::Existing { content, .. },
                None,
                Some(backup),
            ) if content.digest == backup.digest && content.size_bytes == backup.size_bytes => true,
            (
                ManagedMutationOperation::Move,
                ExpectedWorkspaceBaseV1::Existing { content, .. },
                None,
                Some(backup),
            ) if content.digest == backup.digest && content.size_bytes == backup.size_bytes => true,
            _ => false,
        };
        if !valid_destination || !valid_shape {
            return Err(InvalidManagedMutation::InvalidOperationShape);
        }
        Ok(Self {
            mutation_id,
            workspace_id,
            relative_target,
            move_destination,
            operation,
            expected_base,
            proposed,
            proposed_permissions: None,
            backup,
            tool_intent,
            phase: ManagedMutationPhase::Prepared,
        })
    }

    pub fn schema_version(&self) -> u16 {
        MANAGED_MUTATION_RECORD_SCHEMA_VERSION_V1
    }

    pub fn mutation_id(&self) -> &WorkspaceMutationId {
        &self.mutation_id
    }

    pub fn workspace_id(&self) -> &WorkspaceId {
        &self.workspace_id
    }

    pub fn relative_target(&self) -> &WorkspaceRelativePathV1 {
        &self.relative_target
    }

    pub fn operation(&self) -> ManagedMutationOperation {
        self.operation
    }

    pub fn move_destination(&self) -> Option<&WorkspaceRelativePathV1> {
        self.move_destination.as_ref()
    }

    pub fn expected_base(&self) -> &ExpectedWorkspaceBaseV1 {
        &self.expected_base
    }

    pub fn proposed(&self) -> Option<&CasBlobReferenceV1> {
        self.proposed.as_ref()
    }

    pub fn proposed_permissions(&self) -> Option<u32> {
        self.proposed_permissions
    }

    pub fn with_proposed_permissions(
        mut self,
        permissions: u32,
    ) -> Result<Self, InvalidManagedMutation> {
        if permissions > 0o777 {
            return Err(InvalidManagedMutation::InvalidProposedPermissions);
        }
        if matches!(
            self.operation,
            ManagedMutationOperation::Delete | ManagedMutationOperation::Move
        ) {
            return Err(InvalidManagedMutation::ProposedPermissionsNotAllowed);
        }
        self.proposed_permissions = Some(permissions);
        Ok(self)
    }

    pub fn backup(&self) -> Option<&CasBlobReferenceV1> {
        self.backup.as_ref()
    }

    pub fn tool_intent(&self) -> &ToolIntentBindingV1 {
        &self.tool_intent
    }

    pub fn phase(&self) -> ManagedMutationPhase {
        self.phase
    }

    pub fn canonical_intent_arguments(&self) -> String {
        let mut result = String::from("skein-managed-mutation-intent-v1");
        push_field(&mut result, self.mutation_id.as_str());
        push_field(&mut result, self.workspace_id.as_str());
        push_field(&mut result, self.relative_target.as_str());
        push_field(&mut result, self.operation.as_str());
        match &self.expected_base {
            ExpectedWorkspaceBaseV1::Absent => push_field(&mut result, "absent"),
            ExpectedWorkspaceBaseV1::Existing { identity, content } => {
                push_field(&mut result, "existing");
                push_bytes(&mut result, identity.as_bytes());
                push_blob(&mut result, content);
            }
        }
        push_optional_blob(&mut result, self.proposed.as_ref());
        push_optional_blob(&mut result, self.backup.as_ref());
        match self.proposed_permissions {
            Some(permissions) => {
                push_field(&mut result, "some");
                push_field(&mut result, &permissions.to_string());
            }
            None => push_field(&mut result, "none"),
        }
        if let Some(destination) = &self.move_destination {
            push_field(&mut result, destination.as_str());
        }
        result
    }
}

fn push_optional_blob(output: &mut String, value: Option<&CasBlobReferenceV1>) {
    match value {
        Some(value) => {
            push_field(output, "some");
            push_blob(output, value);
        }
        None => push_field(output, "none"),
    }
}

fn push_blob(output: &mut String, value: &CasBlobReferenceV1) {
    push_field(output, &value.digest.to_lower_hex());
    push_field(output, &value.size_bytes.to_string());
    push_field(output, &value.media_type);
    push_field(output, value.sensitivity.as_str());
}

fn push_field(output: &mut String, value: &str) {
    output.push('|');
    output.push_str(&value.len().to_string());
    output.push(':');
    output.push_str(value);
}

fn push_bytes(output: &mut String, bytes: &[u8]) {
    output.push('|');
    output.push_str(&(bytes.len() * 2).to_string());
    output.push(':');
    for byte in bytes {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidManagedMutation {
    EmptyRelativeTarget,
    RelativeTargetTooLarge,
    TooManyRelativeTargetComponents,
    NonCanonicalRelativeTarget,
    EmptyPlatformIdentity,
    PlatformIdentityTooLarge,
    InvalidSha256Digest,
    InvalidMediaType,
    BlobTooLarge,
    InvalidOperationShape,
    InvalidProposedPermissions,
    ProposedPermissionsNotAllowed,
}

impl fmt::Display for InvalidManagedMutation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::EmptyRelativeTarget => "managed mutation target must not be empty",
            Self::RelativeTargetTooLarge => "managed mutation target exceeds its byte bound",
            Self::TooManyRelativeTargetComponents => {
                "managed mutation target has too many components"
            }
            Self::NonCanonicalRelativeTarget => {
                "managed mutation target is not a canonical relative path"
            }
            Self::EmptyPlatformIdentity => "platform file identity must not be empty",
            Self::PlatformIdentityTooLarge => "platform file identity exceeds its bound",
            Self::InvalidSha256Digest => "SHA-256 digest must be 64 lowercase hexadecimal bytes",
            Self::InvalidMediaType => "CAS media type is empty, oversized, or contains controls",
            Self::BlobTooLarge => "managed mutation blob exceeds its configured bound",
            Self::InvalidOperationShape => {
                "managed mutation operation, base, proposed, and backup do not agree"
            }
            Self::InvalidProposedPermissions => {
                "proposed ordinary permissions must contain only 0o777 bits"
            }
            Self::ProposedPermissionsNotAllowed => {
                "proposed permissions are allowed only for create or replace mutations"
            }
        };
        formatter.write_str(message)
    }
}

impl Error for InvalidManagedMutation {}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(operation: ManagedMutationOperation) -> ManagedMutationRecordV1 {
        let mutation_id = WorkspaceMutationId::new("permissions-mutation").unwrap();
        let workspace_id = WorkspaceId::new("permissions-workspace").unwrap();
        let relative_target = WorkspaceRelativePathV1::new("script.sh").unwrap();
        let content = CasBlobReferenceV1::new(
            Sha256Digest::from_bytes([7; 32]),
            1,
            "application/octet-stream",
            CasSensitivity::Workspace,
        )
        .unwrap();
        let tool_intent = ToolIntentBindingV1::new(
            SessionId::new("permissions-session").unwrap(),
            TurnId::new("permissions-turn").unwrap(),
            ModelAttemptId::new("permissions-attempt").unwrap(),
            ToolCallId::new("permissions-call").unwrap(),
            IntentDigest::new("permissions-intent").unwrap(),
            EffectId::new("permissions-effect").unwrap(),
        );
        if operation == ManagedMutationOperation::Move {
            return ManagedMutationRecordV1::new_move(
                mutation_id,
                workspace_id,
                relative_target,
                WorkspaceRelativePathV1::new("moved-script.sh").unwrap(),
                ExpectedWorkspaceBaseV1::Existing {
                    identity: PlatformFileIdentityV1::new(b"identity".to_vec()).unwrap(),
                    content: content.clone(),
                },
                content,
                tool_intent,
            )
            .unwrap();
        }
        let (expected_base, proposed, backup) = match operation {
            ManagedMutationOperation::Create => {
                (ExpectedWorkspaceBaseV1::Absent, Some(content), None)
            }
            ManagedMutationOperation::Replace => (
                ExpectedWorkspaceBaseV1::Existing {
                    identity: PlatformFileIdentityV1::new(b"identity".to_vec()).unwrap(),
                    content: content.clone(),
                },
                Some(content.clone()),
                Some(content),
            ),
            ManagedMutationOperation::Delete => (
                ExpectedWorkspaceBaseV1::Existing {
                    identity: PlatformFileIdentityV1::new(b"identity".to_vec()).unwrap(),
                    content: content.clone(),
                },
                None,
                Some(content),
            ),
            ManagedMutationOperation::Move => unreachable!("Move returned above"),
        };
        ManagedMutationRecordV1::new(
            mutation_id,
            workspace_id,
            relative_target,
            operation,
            expected_base,
            proposed,
            backup,
            tool_intent,
        )
        .unwrap()
    }

    #[test]
    fn proposed_permissions_are_bounded_operation_scoped_and_intent_bound() {
        let create = record(ManagedMutationOperation::Create);
        let explicit = create.clone().with_proposed_permissions(0o777).unwrap();
        assert_eq!(explicit.proposed_permissions(), Some(0o777));
        assert_ne!(
            create.canonical_intent_arguments(),
            explicit.canonical_intent_arguments()
        );
        assert_eq!(
            create.with_proposed_permissions(0o1000).unwrap_err(),
            InvalidManagedMutation::InvalidProposedPermissions
        );
        assert_eq!(
            record(ManagedMutationOperation::Delete)
                .with_proposed_permissions(0o600)
                .unwrap_err(),
            InvalidManagedMutation::ProposedPermissionsNotAllowed
        );
        assert_eq!(
            record(ManagedMutationOperation::Move)
                .with_proposed_permissions(0o600)
                .unwrap_err(),
            InvalidManagedMutation::ProposedPermissionsNotAllowed
        );
    }

    #[test]
    fn move_record_binds_distinct_source_and_destination_paths() {
        let movement = record(ManagedMutationOperation::Move);
        assert_eq!(movement.relative_target().as_str(), "script.sh");
        assert_eq!(
            movement
                .move_destination()
                .map(WorkspaceRelativePathV1::as_str),
            Some("moved-script.sh")
        );
        assert_eq!(movement.proposed(), None);
        assert_eq!(movement.proposed_permissions(), None);
        assert_eq!(
            movement.backup(),
            Some(match movement.expected_base() {
                ExpectedWorkspaceBaseV1::Existing { content, .. } => content,
                ExpectedWorkspaceBaseV1::Absent => unreachable!(),
            })
        );

        let mut changed_destination = movement.clone();
        changed_destination.move_destination =
            Some(WorkspaceRelativePathV1::new("other.sh").unwrap());
        assert_ne!(
            movement.canonical_intent_arguments(),
            changed_destination.canonical_intent_arguments()
        );
    }

    #[test]
    fn move_constructor_rejects_invalid_shape_and_same_path() {
        let content = CasBlobReferenceV1::new(
            Sha256Digest::from_bytes([7; 32]),
            1,
            "application/octet-stream",
            CasSensitivity::Workspace,
        )
        .unwrap();
        let expected_base = ExpectedWorkspaceBaseV1::Existing {
            identity: PlatformFileIdentityV1::new(b"identity".to_vec()).unwrap(),
            content: content.clone(),
        };
        let intent = ToolIntentBindingV1::new(
            SessionId::new("permissions-session").unwrap(),
            TurnId::new("permissions-turn").unwrap(),
            ModelAttemptId::new("permissions-attempt").unwrap(),
            ToolCallId::new("permissions-call").unwrap(),
            IntentDigest::new("permissions-intent").unwrap(),
            EffectId::new("permissions-effect").unwrap(),
        );
        let same_path = ManagedMutationRecordV1::new_move(
            WorkspaceMutationId::new("same-path-mutation").unwrap(),
            WorkspaceId::new("permissions-workspace").unwrap(),
            WorkspaceRelativePathV1::new("script.sh").unwrap(),
            WorkspaceRelativePathV1::new("script.sh").unwrap(),
            expected_base.clone(),
            content.clone(),
            intent.clone(),
        );
        assert_eq!(
            same_path.unwrap_err(),
            InvalidManagedMutation::InvalidOperationShape
        );

        let wrong_backup = CasBlobReferenceV1::new(
            Sha256Digest::from_bytes([8; 32]),
            1,
            "application/octet-stream",
            CasSensitivity::Workspace,
        )
        .unwrap();
        let mismatch = ManagedMutationRecordV1::new_move(
            WorkspaceMutationId::new("mismatch-mutation").unwrap(),
            WorkspaceId::new("permissions-workspace").unwrap(),
            WorkspaceRelativePathV1::new("script.sh").unwrap(),
            WorkspaceRelativePathV1::new("moved-script.sh").unwrap(),
            expected_base,
            wrong_backup,
            intent,
        );
        assert_eq!(
            mismatch.unwrap_err(),
            InvalidManagedMutation::InvalidOperationShape
        );
    }
}
