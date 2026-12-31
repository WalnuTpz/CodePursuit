//! Versioned wire contracts shared by the CodePursuit runtime and its clients.
//!
//! These data-transfer types describe commands, durable facts, transient live
//! signals, and runtime snapshots. Domain transition rules remain in
//! `codepursuit-core`.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashSet;
use std::error::Error;
use std::fmt;

/// A semver-like schema version for one protocol class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchemaVersion {
    pub major: u16,
    pub minor: u16,
}

pub const DURABLE_EVENT_SCHEMA_VERSION: SchemaVersion = SchemaVersion { major: 1, minor: 7 };
pub const PROVIDER_LIVE_SIGNAL_SCHEMA_VERSION: SchemaVersion = SchemaVersion { major: 1, minor: 0 };
pub const CANONICAL_DIGEST_INPUT_VERSION_V1: CanonicalDigestInputVersion =
    CanonicalDigestInputVersion(1);

fn require_supported_major<E>(
    observed: SchemaVersion,
    supported: SchemaVersion,
    protocol_class: &str,
) -> Result<(), E>
where
    E: serde::de::Error,
{
    if observed.major == supported.major && observed.minor <= supported.minor {
        Ok(())
    } else {
        Err(E::custom(format_args!(
            "unsupported {protocol_class} schema {}.{}; latest supported version is {}.{}",
            observed.major, observed.minor, supported.major, supported.minor
        )))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidIdentifier {
    kind: &'static str,
}

impl InvalidIdentifier {
    pub fn kind(&self) -> &'static str {
        self.kind
    }
}

impl fmt::Display for InvalidIdentifier {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} must not be empty", self.kind)
    }
}

impl Error for InvalidIdentifier {}

macro_rules! string_identifier {
    ($($name:ident),+ $(,)?) => {
        $(
            #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
            #[serde(transparent)]
            pub struct $name(String);

            impl $name {
                pub fn new(value: impl Into<String>) -> Result<Self, InvalidIdentifier> {
                    let value = value.into();
                    if value.trim().is_empty() {
                        Err(InvalidIdentifier { kind: stringify!($name) })
                    } else {
                        Ok(Self(value))
                    }
                }

                pub fn as_str(&self) -> &str {
                    &self.0
                }
            }

            impl<'de> Deserialize<'de> for $name {
                fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
                where
                    D: Deserializer<'de>,
                {
                    let value = String::deserialize(deserializer)?;
                    Self::new(value).map_err(<D::Error as serde::de::Error>::custom)
                }
            }
        )+
    };
}

string_identifier!(
    CommandId,
    EventId,
    SessionId,
    TurnId,
    ModelAttemptId,
    EffectId,
    ToolCallId,
    ApprovalId,
    AssistantItemId,
    WorkspaceId,
    WorkspaceMutationId,
    CheckpointId,
    TimestampSource,
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderLiveToolCall {
    pub tool_call_id: ToolCallId,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderLiveSignal {
    pub schema_version: SchemaVersion,
    pub attempt_id: ModelAttemptId,
    pub assistant_text: String,
    pub public_reasoning: String,
    pub tool_calls: Vec<ProviderLiveToolCall>,
    pub response_bytes: u64,
}

impl ProviderLiveSignal {
    pub fn new(
        attempt_id: ModelAttemptId,
        assistant_text: String,
        public_reasoning: String,
        tool_calls: Vec<ProviderLiveToolCall>,
    ) -> Self {
        Self {
            schema_version: PROVIDER_LIVE_SIGNAL_SCHEMA_VERSION,
            attempt_id,
            assistant_text,
            public_reasoning,
            tool_calls,
            response_bytes: 0,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderLiveSignalWire {
    schema_version: SchemaVersion,
    attempt_id: ModelAttemptId,
    assistant_text: String,
    public_reasoning: String,
    tool_calls: Vec<ProviderLiveToolCall>,
    response_bytes: u64,
}

impl<'de> Deserialize<'de> for ProviderLiveSignal {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ProviderLiveSignalWire::deserialize(deserializer)?;
        require_supported_major::<D::Error>(
            wire.schema_version,
            PROVIDER_LIVE_SIGNAL_SCHEMA_VERSION,
            "Provider live signal",
        )?;
        Ok(Self {
            schema_version: wire.schema_version,
            attempt_id: wire.attempt_id,
            assistant_text: wire.assistant_text,
            public_reasoning: wire.public_reasoning,
            tool_calls: wire.tool_calls,
            response_bytes: wire.response_bytes,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Revision(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EventSequence(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CanonicalDigestInputVersion(pub u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContextEpoch(pub u64);

macro_rules! empty_payloads {
    ($($name:ident),+ $(,)?) => {
        $(
            #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
            #[serde(deny_unknown_fields)]
            pub struct $name {}
        )+
    };
}

empty_payloads!(
    TurnStartedPayload,
    TurnCommitStartedPayload,
    TurnCommittedPayload,
    TurnInterruptedPayload,
    RecoveryRequiredPayload,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum TurnFailureReason {
    ToolFeedbackLimit { limit: u16 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnFailedPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<TurnFailureReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewComparisonMode {
    Exact,
    MergeBase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewBranchTarget {
    pub base_ref: String,
    pub head_ref: String,
    pub comparison: ReviewComparisonMode,
    pub base_ref_commit: String,
}

/// The durable local fact recorded before a direct read-only review child is
/// allowed to contact its Provider.  This is deliberately independent from a
/// model attempt: a review has a user supplied task and a deterministic child
/// Session identity, but no parent Provider request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewStartedPayload {
    pub turn_id: TurnId,
    pub workspace_id: WorkspaceId,
    pub target: String,
    pub task: String,
    pub scope: String,
    pub resolved_base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<ReviewBranchTarget>,
    pub selected_paths: Vec<String>,
    pub child_session_id: SessionId,
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewOutcomeCommittedPayload {
    pub turn_id: TurnId,
    pub outcome: EffectOutcome,
    pub result: Option<ToolResult>,
}

/// The complete filesystem and network boundary selected for a user shell
/// Turn. The shell interface does not allow partially specified scopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalShellScope {
    Workspace,
    Host,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalShellStartedPayload {
    pub turn_id: TurnId,
    pub command: String,
    pub scope: LocalShellScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalShellOutcomeCommittedPayload {
    pub turn_id: TurnId,
    pub outcome: EffectOutcome,
    pub result: Option<ToolResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelAttemptStartedPayload {
    pub attempt_id: ModelAttemptId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantItemCommittedPayload {
    pub attempt_id: ModelAttemptId,
    pub assistant_item_id: AssistantItemId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolProposalRecordedPayload {
    pub attempt_id: ModelAttemptId,
    pub tool_call_id: ToolCallId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRequestedPayload {
    pub approval_id: ApprovalId,
    pub attempt_id: ModelAttemptId,
    pub tool_call_id: ToolCallId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalDecision {
    AllowOnce,
    Deny,
    StandingGrant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalResolvedPayload {
    pub approval_id: ApprovalId,
    pub attempt_id: ModelAttemptId,
    pub tool_call_id: ToolCallId,
    pub decision: ApprovalDecision,
    #[serde(deserialize_with = "deserialize_required_rejection_note")]
    pub rejection_note: Option<String>,
}

fn deserialize_required_rejection_note<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectPreparedPayload {
    pub attempt_id: ModelAttemptId,
    pub tool_call_id: ToolCallId,
    pub effect_id: EffectId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectExecutionStartedPayload {
    pub attempt_id: ModelAttemptId,
    pub tool_call_id: ToolCallId,
    pub effect_id: EffectId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EffectOutcome {
    Applied,
    Cancelled,
    TimedOut,
    Failed,
    OutcomeUnknown,
}

pub const MAX_TOOL_RESULT_BYTES: usize = 64 * 1024;
pub const MAX_TOOL_IMAGE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_TOOL_IMAGE_REFERENCES: usize = 8;
const MAX_WEB_SOURCE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MCP_RESULT_BYTES: u64 = 64 * 1024 * 1024;

/// The two process streams that may have a separately retained diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutputStream {
    Stdout,
    Stderr,
}

impl ToolOutputStream {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// A logical handle for a bounded process-output diagnostic.
///
/// The digest is an opaque string at this protocol layer. Storage validates it
/// with the canonical `codepursuit-core` SHA-256 type before creating an ownership
/// row; keeping that type out of protocol preserves the dependency direction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolOutputReference {
    pub stream: ToolOutputStream,
    pub digest: String,
    pub stored_bytes: u64,
    pub head_bytes: u64,
    pub unavailable_bytes: u64,
}

/// An image retained in CAS as part of the original ToolResult.
///
/// The digest and media metadata are deliberately opaque to Provider-neutral
/// protocol consumers; image bytes are resolved by Core through its existing
/// attachment reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolImageReference {
    pub digest: String,
    pub size_bytes: u64,
    pub media_type: String,
}

impl ToolImageReference {
    fn is_valid(&self) -> bool {
        self.digest.len() == 64
            && self
                .digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            && self.size_bytes > 0
            && self.size_bytes <= MAX_TOOL_IMAGE_BYTES as u64
            && matches!(
                self.media_type.as_str(),
                "image/png" | "image/jpeg" | "image/webp"
            )
    }
}

/// The representation of the text retained for a web source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSourceRepresentation {
    Utf8Text,
    HtmlText,
}

/// The original response metadata and representation of a web source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSourceMetadata {
    pub url: String,
    pub http_status: u16,
    pub mime: String,
    pub retrieved_at_unix_ms: u64,
    pub representation: WebSourceRepresentation,
}

/// A reference to the converted text retained in CAS for a web source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSourceReference {
    pub digest: String,
    pub size_bytes: u64,
    pub source: WebSourceMetadata,
}

impl WebSourceReference {
    fn is_valid(&self) -> bool {
        self.digest.len() == 64
            && self
                .digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            && self.size_bytes <= MAX_WEB_SOURCE_BYTES
            && !self.source.url.is_empty()
            && self.source.url.len() <= 8192
            && !self.source.url.contains(['\r', '\n'])
            && (200..=299).contains(&self.source.http_status)
            && !self.source.mime.is_empty()
            && self.source.mime.len() <= 512
            && !self.source.mime.contains(['\r', '\n'])
    }
}

/// The representation selected from a complete MCP tool response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpResultRepresentation {
    Utf8Text,
    StructuredJson,
}

/// The locally bound identity and representation of an MCP tool result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpResultMetadata {
    pub server_id: String,
    pub tool_name: String,
    pub resources: Vec<String>,
    pub egress_destinations: Vec<String>,
    pub representation: McpResultRepresentation,
}

/// A reference to the complete selected text retained for a long MCP result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpResultReference {
    pub digest: String,
    pub size_bytes: u64,
    pub source: McpResultMetadata,
}

impl McpResultReference {
    fn is_valid(&self) -> bool {
        self.digest.len() == 64
            && self
                .digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            && self.size_bytes > MAX_TOOL_RESULT_BYTES as u64
            && self.size_bytes <= MAX_MCP_RESULT_BYTES
            && !self.source.server_id.trim().is_empty()
            && !self.source.tool_name.trim().is_empty()
            && self
                .source
                .resources
                .iter()
                .all(|resource| !resource.trim().is_empty())
            && self
                .source
                .egress_destinations
                .iter()
                .all(|destination| !destination.trim().is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolResultSensitivity {
    Public,
    Workspace,
    Sensitive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolResultInjectionBoundary {
    ToolOutput,
    UntrustedExternal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "kind", content = "value")]
pub enum ToolResultContent {
    Text(String),
    Json(String),
}

impl ToolResultContent {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Text(value) | Self::Json(value) => value,
        }
    }
}

/// A user-authored approval rejection note carried across a trusted child
/// Session boundary. Hosts construct this metadata from committed child
/// approval records; it is kept separate from ToolResult content because the
/// latter remains ordinary untrusted tool output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRejectionFeedback {
    pub source_session_id: SessionId,
    pub source_turn_id: TurnId,
    pub source_attempt_id: ModelAttemptId,
    pub source_tool_call_id: ToolCallId,
    pub source_approval_id: ApprovalId,
    /// SHA-256 digest of the source tool intent in canonical
    /// `sha256:<lowercase hex>` form.
    pub source_intent_digest: String,
    /// Exact user-authored bytes accepted by the child Session.
    pub note: String,
}

impl ApprovalRejectionFeedback {
    fn has_valid_digest(&self) -> bool {
        self.source_intent_digest.len() == 71
            && self.source_intent_digest.starts_with("sha256:")
            && self
                .source_intent_digest
                .bytes()
                .skip(7)
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolResult {
    sensitivity: ToolResultSensitivity,
    injection_boundary: ToolResultInjectionBoundary,
    content: ToolResultContent,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    output_references: Vec<ToolOutputReference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    image_references: Vec<ToolImageReference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    web_source: Option<Box<WebSourceReference>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mcp_result: Option<Box<McpResultReference>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    approval_rejection_feedback: Vec<ApprovalRejectionFeedback>,
}

impl ToolResult {
    pub fn text(
        value: impl Into<String>,
        sensitivity: ToolResultSensitivity,
        injection_boundary: ToolResultInjectionBoundary,
    ) -> Result<Self, InvalidToolResult> {
        Self::new(
            ToolResultContent::Text(value.into()),
            sensitivity,
            injection_boundary,
        )
    }

    pub fn json(
        value: impl Into<String>,
        sensitivity: ToolResultSensitivity,
        injection_boundary: ToolResultInjectionBoundary,
    ) -> Result<Self, InvalidToolResult> {
        let value = value.into();
        if value.len() > MAX_TOOL_RESULT_BYTES {
            return Err(InvalidToolResult::TooLarge {
                observed: value.len(),
                maximum: MAX_TOOL_RESULT_BYTES,
            });
        }
        if serde_json::from_str::<serde_json::Value>(&value).is_err() {
            return Err(InvalidToolResult::InvalidJson);
        }
        Ok(Self {
            sensitivity,
            injection_boundary,
            content: ToolResultContent::Json(value),
            output_references: Vec::new(),
            image_references: Vec::new(),
            web_source: None,
            mcp_result: None,
            approval_rejection_feedback: Vec::new(),
        })
    }

    fn new(
        content: ToolResultContent,
        sensitivity: ToolResultSensitivity,
        injection_boundary: ToolResultInjectionBoundary,
    ) -> Result<Self, InvalidToolResult> {
        let observed = content.as_str().len();
        if observed > MAX_TOOL_RESULT_BYTES {
            return Err(InvalidToolResult::TooLarge {
                observed,
                maximum: MAX_TOOL_RESULT_BYTES,
            });
        }
        Ok(Self {
            sensitivity,
            injection_boundary,
            content,
            output_references: Vec::new(),
            image_references: Vec::new(),
            web_source: None,
            mcp_result: None,
            approval_rejection_feedback: Vec::new(),
        })
    }

    pub fn with_output_references(
        mut self,
        output_references: Vec<ToolOutputReference>,
    ) -> Result<Self, InvalidToolResult> {
        if output_references.len() > 2 {
            return Err(InvalidToolResult::TooManyOutputReferences);
        }
        if output_references.len() == 2
            && output_references[0].stream == output_references[1].stream
        {
            return Err(InvalidToolResult::DuplicateOutputStream);
        }
        self.output_references = output_references;
        Ok(self)
    }

    pub fn sensitivity(&self) -> ToolResultSensitivity {
        self.sensitivity
    }

    pub fn injection_boundary(&self) -> ToolResultInjectionBoundary {
        self.injection_boundary
    }

    pub fn content(&self) -> &ToolResultContent {
        &self.content
    }

    pub fn len(&self) -> usize {
        self.content.as_str().len()
    }

    pub fn is_empty(&self) -> bool {
        self.content.as_str().is_empty()
    }

    pub fn output_references(&self) -> &[ToolOutputReference] {
        &self.output_references
    }

    /// Attach trusted, exact approval rejection records to this result
    /// envelope. The content and injection boundary are left unchanged.
    pub fn with_approval_rejection_feedback(
        mut self,
        feedback: Vec<ApprovalRejectionFeedback>,
    ) -> Result<Self, InvalidToolResult> {
        if let Some(record) = feedback
            .iter()
            .find(|record| record.note.len() > MAX_TOOL_RESULT_BYTES)
        {
            return Err(InvalidToolResult::ApprovalRejectionNoteTooLarge {
                observed: record.note.len(),
                maximum: MAX_TOOL_RESULT_BYTES,
            });
        }
        if feedback
            .iter()
            .any(|record| !record.has_valid_digest() || record.note.trim().is_empty())
        {
            return Err(InvalidToolResult::InvalidApprovalRejectionFeedback);
        }
        self.approval_rejection_feedback = feedback;
        Ok(self)
    }

    pub fn approval_rejection_feedback(&self) -> &[ApprovalRejectionFeedback] {
        &self.approval_rejection_feedback
    }

    /// Remove the trusted sidecar when exposing a canonical outcome as
    /// provider-facing tool output. Durable serialization retains it on the
    /// original value.
    pub fn without_approval_rejection_feedback(&self) -> Self {
        let mut result = self.clone();
        result.approval_rejection_feedback.clear();
        result
    }

    pub fn with_image_references(
        mut self,
        image_references: Vec<ToolImageReference>,
    ) -> Result<Self, InvalidToolResult> {
        if image_references.len() > MAX_TOOL_IMAGE_REFERENCES {
            return Err(InvalidToolResult::TooManyImageReferences);
        }
        if image_references
            .iter()
            .any(|reference| !reference.is_valid())
        {
            return Err(InvalidToolResult::InvalidImageReference);
        }
        self.image_references = image_references;
        Ok(self)
    }

    pub fn image_references(&self) -> &[ToolImageReference] {
        &self.image_references
    }

    pub fn with_web_source(
        mut self,
        web_source: Option<WebSourceReference>,
    ) -> Result<Self, InvalidToolResult> {
        if let Some(reference) = &web_source {
            if self.sensitivity != ToolResultSensitivity::Public
                || self.injection_boundary != ToolResultInjectionBoundary::UntrustedExternal
            {
                return Err(InvalidToolResult::InvalidWebSourceBoundary);
            }
            if !reference.is_valid() {
                return Err(InvalidToolResult::InvalidWebSourceReference);
            }
        }
        self.web_source = web_source.map(Box::new);
        Ok(self)
    }

    pub fn web_source(&self) -> Option<&WebSourceReference> {
        self.web_source.as_deref()
    }

    pub fn with_mcp_result(
        mut self,
        mcp_result: Option<McpResultReference>,
    ) -> Result<Self, InvalidToolResult> {
        if let Some(reference) = &mcp_result {
            if self.injection_boundary != ToolResultInjectionBoundary::UntrustedExternal {
                return Err(InvalidToolResult::InvalidMcpResultBoundary);
            }
            if !reference.is_valid() {
                return Err(InvalidToolResult::InvalidMcpResultReference);
            }
        }
        self.mcp_result = mcp_result.map(Box::new);
        Ok(self)
    }

    pub fn mcp_result(&self) -> Option<&McpResultReference> {
        self.mcp_result.as_deref()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolResultWire {
    sensitivity: ToolResultSensitivity,
    injection_boundary: ToolResultInjectionBoundary,
    content: ToolResultContent,
    #[serde(default)]
    output_references: Vec<ToolOutputReference>,
    #[serde(default)]
    image_references: Vec<ToolImageReference>,
    #[serde(default)]
    web_source: Option<WebSourceReference>,
    #[serde(default)]
    mcp_result: Option<McpResultReference>,
    #[serde(default)]
    approval_rejection_feedback: Vec<ApprovalRejectionFeedback>,
}

impl<'de> Deserialize<'de> for ToolResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ToolResultWire::deserialize(deserializer)?;
        let result = match wire.content {
            ToolResultContent::Text(value) => {
                Self::text(value, wire.sensitivity, wire.injection_boundary)
            }
            ToolResultContent::Json(value) => {
                Self::json(value, wire.sensitivity, wire.injection_boundary)
            }
        }
        .map_err(<D::Error as serde::de::Error>::custom)?;
        result
            .with_output_references(wire.output_references)
            .map_err(<D::Error as serde::de::Error>::custom)?
            .with_image_references(wire.image_references)
            .map_err(<D::Error as serde::de::Error>::custom)?
            .with_web_source(wire.web_source)
            .map_err(<D::Error as serde::de::Error>::custom)?
            .with_mcp_result(wire.mcp_result)
            .map_err(<D::Error as serde::de::Error>::custom)?
            .with_approval_rejection_feedback(wire.approval_rejection_feedback)
            .map_err(<D::Error as serde::de::Error>::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidToolResult {
    TooLarge { observed: usize, maximum: usize },
    InvalidJson,
    TooManyOutputReferences,
    DuplicateOutputStream,
    TooManyImageReferences,
    InvalidImageReference,
    InvalidWebSourceReference,
    InvalidWebSourceBoundary,
    InvalidMcpResultReference,
    InvalidMcpResultBoundary,
    InvalidApprovalRejectionFeedback,
    ApprovalRejectionNoteTooLarge { observed: usize, maximum: usize },
}

impl fmt::Display for InvalidToolResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { observed, maximum } => {
                write!(
                    formatter,
                    "Tool result is {observed} bytes; maximum is {maximum}"
                )
            }
            Self::InvalidJson => write!(formatter, "Tool JSON result is invalid"),
            Self::TooManyOutputReferences => {
                write!(formatter, "Tool result has more than two output references")
            }
            Self::DuplicateOutputStream => {
                write!(
                    formatter,
                    "Tool result has duplicate output stream references"
                )
            }
            Self::TooManyImageReferences => write!(
                formatter,
                "Tool result has more than {MAX_TOOL_IMAGE_REFERENCES} image references"
            ),
            Self::InvalidImageReference => {
                write!(formatter, "Tool result has an invalid image reference")
            }
            Self::InvalidWebSourceReference => {
                write!(formatter, "Tool result has an invalid web source reference")
            }
            Self::InvalidWebSourceBoundary => write!(
                formatter,
                "Tool result with a web source must be Public and UntrustedExternal"
            ),
            Self::InvalidMcpResultReference => {
                write!(formatter, "Tool result has an invalid MCP result reference")
            }
            Self::InvalidMcpResultBoundary => write!(
                formatter,
                "Tool result with an MCP result must be UntrustedExternal"
            ),
            Self::InvalidApprovalRejectionFeedback => {
                write!(
                    formatter,
                    "Tool result has invalid approval rejection feedback"
                )
            }
            Self::ApprovalRejectionNoteTooLarge { observed, maximum } => write!(
                formatter,
                "approval rejection note is {observed} bytes; maximum is {maximum}"
            ),
        }
    }
}

impl Error for InvalidToolResult {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EffectOutcomeRecordedPayload {
    pub attempt_id: ModelAttemptId,
    pub tool_call_id: ToolCallId,
    pub effect_id: EffectId,
    pub outcome: EffectOutcome,
    pub result: Option<ToolResult>,
}

fn deserialize_required_tool_result<'de, D>(deserializer: D) -> Result<Option<ToolResult>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<ToolResult>::deserialize(deserializer)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EffectOutcomeRecordedPayloadWire {
    attempt_id: ModelAttemptId,
    tool_call_id: ToolCallId,
    effect_id: EffectId,
    outcome: EffectOutcome,
    #[serde(deserialize_with = "deserialize_required_tool_result")]
    result: Option<ToolResult>,
}

impl<'de> Deserialize<'de> for EffectOutcomeRecordedPayload {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = EffectOutcomeRecordedPayloadWire::deserialize(deserializer)?;
        Ok(Self {
            attempt_id: wire.attempt_id,
            tool_call_id: wire.tool_call_id,
            effect_id: wire.effect_id,
            outcome: wire.outcome,
            result: wire.result,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMutationPreparedPayload {
    pub mutation_id: WorkspaceMutationId,
    pub effect_id: EffectId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMutationAppliedPayload {
    pub mutation_id: WorkspaceMutationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMutationFinalizedPayload {
    pub mutation_id: WorkspaceMutationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolNotExecutedReason {
    AuthorizationDenied,
    ApprovalDenied,
    InterruptedBeforeStart,
    ProposalRejected { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EffectToolOutcome {
    pub effect_id: EffectId,
    pub outcome: EffectOutcome,
    pub result: Option<ToolResult>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EffectToolOutcomeWire {
    effect_id: EffectId,
    outcome: EffectOutcome,
    #[serde(deserialize_with = "deserialize_required_tool_result")]
    result: Option<ToolResult>,
}

impl<'de> Deserialize<'de> for EffectToolOutcome {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = EffectToolOutcomeWire::deserialize(deserializer)?;
        Ok(Self {
            effect_id: wire.effect_id,
            outcome: wire.outcome,
            result: wire.result,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EffectNotExecutedReason {
    InterruptedBeforeStart,
    PriorEffectDidNotApply,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectNotExecuted {
    pub effect_id: EffectId,
    pub reason: EffectNotExecutedReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "kind", content = "payload")]
pub enum EffectDisposition {
    Observed(EffectToolOutcome),
    NotExecuted(EffectNotExecuted),
}

impl EffectDisposition {
    pub fn effect_id(&self) -> &EffectId {
        match self {
            Self::Observed(outcome) => &outcome.effect_id,
            Self::NotExecuted(outcome) => &outcome.effect_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EffectsToolOutcome {
    effects: Vec<EffectDisposition>,
}

impl EffectsToolOutcome {
    pub fn new(effects: Vec<EffectDisposition>) -> Result<Self, InvalidEffectsToolOutcome> {
        if effects.len() < 2 {
            return Err(InvalidEffectsToolOutcome::TooFewEffects);
        }
        let mut observed = HashSet::with_capacity(effects.len());
        if effects
            .iter()
            .any(|effect| !observed.insert(effect.effect_id().clone()))
        {
            return Err(InvalidEffectsToolOutcome::DuplicateEffectId);
        }
        let mut last_observed = None;
        let mut suffix_reason = None;
        for effect in &effects {
            match effect {
                EffectDisposition::Observed(observed) => {
                    if suffix_reason.is_some()
                        || last_observed.is_some_and(|outcome| outcome != EffectOutcome::Applied)
                    {
                        return Err(InvalidEffectsToolOutcome::InvalidDispositionSequence);
                    }
                    last_observed = Some(observed.outcome);
                }
                EffectDisposition::NotExecuted(not_executed) => {
                    if suffix_reason.is_some_and(|reason| reason != not_executed.reason) {
                        return Err(InvalidEffectsToolOutcome::InvalidDispositionSequence);
                    }
                    if not_executed.reason == EffectNotExecutedReason::PriorEffectDidNotApply
                        && suffix_reason.is_none()
                        && !last_observed.is_some_and(|outcome| outcome != EffectOutcome::Applied)
                    {
                        return Err(InvalidEffectsToolOutcome::InvalidDispositionSequence);
                    }
                    suffix_reason = Some(not_executed.reason);
                }
            }
        }
        Ok(Self { effects })
    }

    pub fn effects(&self) -> &[EffectDisposition] {
        &self.effects
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EffectsToolOutcomeWire {
    effects: Vec<EffectDisposition>,
}

impl<'de> Deserialize<'de> for EffectsToolOutcome {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = EffectsToolOutcomeWire::deserialize(deserializer)?;
        Self::new(wire.effects).map_err(<D::Error as serde::de::Error>::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidEffectsToolOutcome {
    TooFewEffects,
    DuplicateEffectId,
    InvalidDispositionSequence,
}

impl fmt::Display for InvalidEffectsToolOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooFewEffects => write!(
                formatter,
                "ordered Tool outcome requires at least two effect dispositions"
            ),
            Self::DuplicateEffectId => {
                write!(
                    formatter,
                    "ordered Tool outcome contains a duplicate effect ID"
                )
            }
            Self::InvalidDispositionSequence => write!(
                formatter,
                "ordered Tool outcome does not follow the canonical observed-prefix and homogeneous not-executed-suffix sequence"
            ),
        }
    }
}

impl Error for InvalidEffectsToolOutcome {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotExecutedToolOutcome {
    pub reason: ToolNotExecutedReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "kind", content = "payload")]
pub enum CanonicalToolOutcome {
    Effect(EffectToolOutcome),
    Effects(EffectsToolOutcome),
    NotExecuted(NotExecutedToolOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolOutcomeCommittedPayload {
    pub attempt_id: ModelAttemptId,
    pub tool_call_id: ToolCallId,
    pub outcome: CanonicalToolOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextCompactedPayload {
    pub context_epoch: ContextEpoch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "kind", content = "payload")]
pub enum DurableEvent {
    TurnStarted(TurnStartedPayload),
    ReviewStarted(ReviewStartedPayload),
    ReviewOutcomeCommitted(ReviewOutcomeCommittedPayload),
    LocalShellStarted(LocalShellStartedPayload),
    LocalShellOutcomeCommitted(LocalShellOutcomeCommittedPayload),
    ModelAttemptStarted(ModelAttemptStartedPayload),
    AssistantItemCommitted(AssistantItemCommittedPayload),
    ToolProposalRecorded(ToolProposalRecordedPayload),
    ApprovalRequested(ApprovalRequestedPayload),
    ApprovalResolved(ApprovalResolvedPayload),
    EffectPrepared(EffectPreparedPayload),
    EffectExecutionStarted(EffectExecutionStartedPayload),
    EffectOutcomeRecorded(EffectOutcomeRecordedPayload),
    WorkspaceMutationPrepared(WorkspaceMutationPreparedPayload),
    WorkspaceMutationApplied(WorkspaceMutationAppliedPayload),
    WorkspaceMutationFinalized(WorkspaceMutationFinalizedPayload),
    ToolOutcomeCommitted(ToolOutcomeCommittedPayload),
    ContextCompacted(ContextCompactedPayload),
    TurnCommitStarted(TurnCommitStartedPayload),
    TurnCommitted(TurnCommittedPayload),
    TurnInterrupted(TurnInterruptedPayload),
    TurnFailed(TurnFailedPayload),
    RecoveryRequired(RecoveryRequiredPayload),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventTimestamp {
    pub unix_milliseconds: i64,
    pub source: TimestampSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableEventEnvelope {
    pub schema_version: SchemaVersion,
    pub event_id: EventId,
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub sequence: EventSequence,
    pub timestamp: EventTimestamp,
    pub canonical_digest_input_version: CanonicalDigestInputVersion,
    pub event: DurableEvent,
}

#[derive(Serialize)]
struct DurableEventEnvelopeWireRef<'a> {
    schema_version: SchemaVersion,
    event_id: &'a EventId,
    session_id: &'a SessionId,
    turn_id: &'a TurnId,
    sequence: EventSequence,
    timestamp: &'a EventTimestamp,
    canonical_digest_input_version: CanonicalDigestInputVersion,
    event: &'a DurableEvent,
}

impl Serialize for DurableEventEnvelope {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if self.schema_version != DURABLE_EVENT_SCHEMA_VERSION {
            return Err(<S::Error as serde::ser::Error>::custom(format_args!(
                "durable event schema {}.{} is not the current canonical version {}.{}",
                self.schema_version.major,
                self.schema_version.minor,
                DURABLE_EVENT_SCHEMA_VERSION.major,
                DURABLE_EVENT_SCHEMA_VERSION.minor
            )));
        }
        DurableEventEnvelopeWireRef {
            schema_version: self.schema_version,
            event_id: &self.event_id,
            session_id: &self.session_id,
            turn_id: &self.turn_id,
            sequence: self.sequence,
            timestamp: &self.timestamp,
            canonical_digest_input_version: self.canonical_digest_input_version,
            event: &self.event,
        }
        .serialize(serializer)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DurableEventEnvelopeWire {
    schema_version: SchemaVersion,
    event_id: EventId,
    session_id: SessionId,
    turn_id: TurnId,
    sequence: EventSequence,
    timestamp: EventTimestamp,
    canonical_digest_input_version: CanonicalDigestInputVersion,
    event: DurableEvent,
}

impl<'de> Deserialize<'de> for DurableEventEnvelope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = DurableEventEnvelopeWire::deserialize(deserializer)?;
        if wire.schema_version != DURABLE_EVENT_SCHEMA_VERSION {
            return Err(<D::Error as serde::de::Error>::custom(format_args!(
                "unsupported durable event schema {}.{}; supported version is {}.{}",
                wire.schema_version.major,
                wire.schema_version.minor,
                DURABLE_EVENT_SCHEMA_VERSION.major,
                DURABLE_EVENT_SCHEMA_VERSION.minor
            )));
        }
        Ok(Self {
            schema_version: wire.schema_version,
            event_id: wire.event_id,
            session_id: wire.session_id,
            turn_id: wire.turn_id,
            sequence: wire.sequence,
            timestamp: wire.timestamp,
            canonical_digest_input_version: wire.canonical_digest_input_version,
            event: wire.event,
        })
    }
}
