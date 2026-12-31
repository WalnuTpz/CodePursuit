use codepursuit_core::{
    AccountProfileIdentity, ContextLimitSource, ModelContextLimits, PlatformFileIdentityV1,
    ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind, ProviderModelIdentity,
    ProviderServiceTier, ProviderSpeed, ProviderTargetV1, ProviderTransportOptionsFingerprint,
    WorkspaceRootBindingV1,
};
use codepursuit_protocol::{
    CheckpointId, ContextEpoch, EventSequence, Revision, SessionId, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::error::Error;
use std::fmt;

const MAX_CONFIGURATION_SNAPSHOT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionCollaborationMode {
    Build,
    Plan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnthropicThinkingSelection {
    mode: String,
    budget_tokens: Option<u32>,
}

impl AnthropicThinkingSelection {
    pub fn new(mode: impl Into<String>, budget_tokens: Option<u32>) -> Result<Self, String> {
        let mode = mode.into();
        match (mode.as_str(), budget_tokens) {
            ("adaptive", None) => Ok(Self {
                mode,
                budget_tokens,
            }),
            ("enabled", Some(budget_tokens)) => Ok(Self {
                mode,
                budget_tokens: Some(budget_tokens),
            }),
            _ => Err("Anthropic thinking selection has an invalid mode or budget".to_owned()),
        }
    }

    pub fn mode(&self) -> &str {
        &self.mode
    }

    pub fn budget_tokens(&self) -> Option<u32> {
        self.budget_tokens
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiThinkingSelection(GeminiThinkingSelectionKind);

#[derive(Debug, Clone, PartialEq, Eq)]
enum GeminiThinkingSelectionKind {
    Level(String),
    Budget(i32),
}

impl GeminiThinkingSelection {
    pub fn level(value: impl Into<String>) -> Result<Self, String> {
        let value = value.into();
        if value.is_empty()
            || value.len() > 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(
                "Gemini thinking level must be a non-empty ASCII token of at most 64 bytes"
                    .to_owned(),
            );
        }
        Ok(Self(GeminiThinkingSelectionKind::Level(value)))
    }

    pub fn budget(budget_tokens: i32) -> Result<Self, String> {
        if budget_tokens < -1 {
            return Err("Gemini thinking budget must be at least -1".to_owned());
        }
        Ok(Self(GeminiThinkingSelectionKind::Budget(budget_tokens)))
    }

    pub fn level_value(&self) -> Option<&str> {
        match &self.0 {
            GeminiThinkingSelectionKind::Level(value) => Some(value),
            GeminiThinkingSelectionKind::Budget(_) => None,
        }
    }

    pub fn budget_tokens(&self) -> Option<i32> {
        match &self.0 {
            GeminiThinkingSelectionKind::Level(_) => None,
            GeminiThinkingSelectionKind::Budget(value) => Some(*value),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDescriptor {
    provider_target: ProviderTargetV1,
    configuration_snapshot: String,
    collaboration_mode: SessionCollaborationMode,
    reasoning_effort: Option<String>,
    service_tier: Option<ProviderServiceTier>,
    anthropic_speed: Option<ProviderSpeed>,
    anthropic_thinking: Option<AnthropicThinkingSelection>,
    gemini_thinking: Option<GeminiThinkingSelection>,
    response_language: Option<String>,
    model_limits: Option<ModelContextLimits>,
}

impl SessionDescriptor {
    pub fn new(
        provider_target: ProviderTargetV1,
        configuration_snapshot: impl Into<String>,
    ) -> Result<Self, InvalidSessionDescriptor> {
        let configuration_snapshot = configuration_snapshot.into();
        if configuration_snapshot.trim().is_empty() {
            return Err(InvalidSessionDescriptor::EmptyConfiguration);
        }
        if configuration_snapshot.len() > MAX_CONFIGURATION_SNAPSHOT_BYTES {
            return Err(InvalidSessionDescriptor::ConfigurationTooLarge);
        }
        Ok(Self {
            provider_target,
            configuration_snapshot,
            collaboration_mode: SessionCollaborationMode::Build,
            reasoning_effort: None,
            service_tier: None,
            anthropic_speed: None,
            anthropic_thinking: None,
            gemini_thinking: None,
            response_language: None,
            model_limits: None,
        })
    }

    pub fn provider_target(&self) -> &ProviderTargetV1 {
        &self.provider_target
    }

    pub fn configuration_snapshot(&self) -> &str {
        &self.configuration_snapshot
    }

    pub fn with_configuration_snapshot(
        &self,
        configuration_snapshot: impl Into<String>,
    ) -> Result<Self, InvalidSessionDescriptor> {
        let replacement = Self::new(self.provider_target.clone(), configuration_snapshot)?;
        Ok(Self {
            provider_target: replacement.provider_target,
            configuration_snapshot: replacement.configuration_snapshot,
            collaboration_mode: self.collaboration_mode,
            reasoning_effort: self.reasoning_effort.clone(),
            service_tier: self.service_tier.clone(),
            anthropic_speed: self.anthropic_speed.clone(),
            anthropic_thinking: self.anthropic_thinking.clone(),
            gemini_thinking: self.gemini_thinking.clone(),
            response_language: self.response_language.clone(),
            model_limits: self.model_limits.clone(),
        })
    }

    pub fn collaboration_mode(&self) -> SessionCollaborationMode {
        self.collaboration_mode
    }

    pub fn with_collaboration_mode(mut self, collaboration_mode: SessionCollaborationMode) -> Self {
        self.collaboration_mode = collaboration_mode;
        self
    }

    pub fn reasoning_effort(&self) -> Option<&str> {
        self.reasoning_effort.as_deref()
    }

    pub fn with_reasoning_effort(mut self, reasoning_effort: Option<String>) -> Self {
        self.reasoning_effort = reasoning_effort;
        self
    }

    pub fn service_tier(&self) -> Option<&ProviderServiceTier> {
        self.service_tier.as_ref()
    }

    pub fn with_service_tier(mut self, service_tier: Option<ProviderServiceTier>) -> Self {
        self.service_tier = service_tier;
        self
    }

    pub fn anthropic_speed(&self) -> Option<&ProviderSpeed> {
        self.anthropic_speed.as_ref()
    }

    pub fn with_anthropic_speed(mut self, anthropic_speed: Option<ProviderSpeed>) -> Self {
        self.anthropic_speed = anthropic_speed;
        self
    }

    pub fn anthropic_thinking(&self) -> Option<&AnthropicThinkingSelection> {
        self.anthropic_thinking.as_ref()
    }

    pub fn with_anthropic_thinking(
        mut self,
        anthropic_thinking: Option<AnthropicThinkingSelection>,
    ) -> Self {
        self.anthropic_thinking = anthropic_thinking;
        self
    }

    pub fn gemini_thinking(&self) -> Option<&GeminiThinkingSelection> {
        self.gemini_thinking.as_ref()
    }

    pub fn with_gemini_thinking(
        mut self,
        gemini_thinking: Option<GeminiThinkingSelection>,
    ) -> Self {
        self.gemini_thinking = gemini_thinking;
        self
    }

    pub fn response_language(&self) -> Option<&str> {
        self.response_language.as_deref()
    }

    pub fn with_response_language(mut self, response_language: Option<String>) -> Self {
        self.response_language = response_language;
        self
    }

    pub fn model_limits(&self) -> Option<&ModelContextLimits> {
        self.model_limits.as_ref()
    }

    pub fn with_model_limits(mut self, model_limits: Option<ModelContextLimits>) -> Self {
        self.model_limits = model_limits;
        self
    }

    pub fn matches_binding(&self, other: &Self) -> bool {
        self.configuration_snapshot == other.configuration_snapshot
            && self.provider_target.same_connection(&other.provider_target)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidSessionDescriptor {
    EmptyConfiguration,
    ConfigurationTooLarge,
}

impl fmt::Display for InvalidSessionDescriptor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyConfiguration => write!(formatter, "configuration snapshot is empty"),
            Self::ConfigurationTooLarge => {
                write!(formatter, "configuration snapshot is too large")
            }
        }
    }
}

impl Error for InvalidSessionDescriptor {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLineage {
    parent_session_id: SessionId,
    parent_checkpoint_id: CheckpointId,
}

impl SessionLineage {
    pub(crate) fn new(parent_session_id: SessionId, parent_checkpoint_id: CheckpointId) -> Self {
        Self {
            parent_session_id,
            parent_checkpoint_id,
        }
    }

    pub fn parent_session_id(&self) -> &SessionId {
        &self.parent_session_id
    }

    pub fn parent_checkpoint_id(&self) -> &CheckpointId {
        &self.parent_checkpoint_id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckpointPurpose {
    Rewind,
    Fork,
}

impl CheckpointPurpose {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Rewind => "rewind",
            Self::Fork => "fork",
        }
    }

    pub(crate) fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "rewind" => Ok(Self::Rewind),
            "fork" => Ok(Self::Fork),
            _ => Err(format!("unknown checkpoint purpose {value:?}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    checkpoint_id: CheckpointId,
    purpose: CheckpointPurpose,
    session_id: SessionId,
    revision: Revision,
    last_event_sequence: EventSequence,
    ledger_entry_count: u64,
    managed_mutation_count: u64,
    context_epoch: ContextEpoch,
    compacted_ledger_entries: u64,
    descriptor: SessionDescriptor,
    workspaces: Vec<WorkspaceRootBindingV1>,
}

impl Checkpoint {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        checkpoint_id: CheckpointId,
        purpose: CheckpointPurpose,
        session_id: SessionId,
        revision: Revision,
        last_event_sequence: EventSequence,
        ledger_entry_count: u64,
        managed_mutation_count: u64,
        context_epoch: ContextEpoch,
        compacted_ledger_entries: u64,
        descriptor: SessionDescriptor,
        workspaces: Vec<WorkspaceRootBindingV1>,
    ) -> Self {
        Self {
            checkpoint_id,
            purpose,
            session_id,
            revision,
            last_event_sequence,
            ledger_entry_count,
            managed_mutation_count,
            context_epoch,
            compacted_ledger_entries,
            descriptor,
            workspaces,
        }
    }

    pub fn checkpoint_id(&self) -> &CheckpointId {
        &self.checkpoint_id
    }

    pub(crate) fn purpose(&self) -> CheckpointPurpose {
        self.purpose
    }

    pub(crate) fn with_history_prefix(
        mut self,
        ledger_entry_count: u64,
        last_event_sequence: EventSequence,
        compacted_ledger_entries: u64,
    ) -> Self {
        self.ledger_entry_count = ledger_entry_count;
        self.last_event_sequence = last_event_sequence;
        self.compacted_ledger_entries = compacted_ledger_entries;
        self
    }

    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }

    pub fn last_event_sequence(&self) -> EventSequence {
        self.last_event_sequence
    }

    pub fn ledger_entry_count(&self) -> u64 {
        self.ledger_entry_count
    }

    pub fn managed_mutation_count(&self) -> u64 {
        self.managed_mutation_count
    }

    pub fn context_epoch(&self) -> ContextEpoch {
        self.context_epoch
    }

    pub fn compacted_ledger_entries(&self) -> u64 {
        self.compacted_ledger_entries
    }

    pub fn descriptor(&self) -> &SessionDescriptor {
        &self.descriptor
    }

    pub fn workspaces(&self) -> &[WorkspaceRootBindingV1] {
        &self.workspaces
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSessionDescriptor {
    provider_kind: String,
    origin: String,
    base_path: String,
    destination_fingerprint: String,
    account_profile: Option<String>,
    api_surface: String,
    api_revision: String,
    model: String,
    collaboration_mode: SessionCollaborationMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_string"
    )]
    service_tier: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_string"
    )]
    anthropic_speed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    anthropic_thinking: Option<StoredAnthropicThinking>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gemini_thinking: Option<StoredGeminiThinking>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    response_language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_limits: Option<StoredModelLimits>,
    transport_options_fingerprint: String,
    configuration_snapshot: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredAnthropicThinking {
    mode: String,
    budget_tokens: Option<u32>,
}

fn deserialize_present_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

impl StoredAnthropicThinking {
    fn from_selection(value: &AnthropicThinkingSelection) -> Self {
        Self {
            mode: value.mode.clone(),
            budget_tokens: value.budget_tokens,
        }
    }

    fn decode(self) -> Result<AnthropicThinkingSelection, String> {
        AnthropicThinkingSelection::new(self.mode, self.budget_tokens)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredGeminiThinking {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_value"
    )]
    level: Option<Value>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_value"
    )]
    budget_tokens: Option<Value>,
}

impl StoredGeminiThinking {
    fn from_selection(value: &GeminiThinkingSelection) -> Self {
        Self {
            level: value
                .level_value()
                .map(|value| Value::String(value.to_owned())),
            budget_tokens: value.budget_tokens().map(Value::from),
        }
    }

    fn decode(self) -> Result<GeminiThinkingSelection, String> {
        match (self.level, self.budget_tokens) {
            (Some(level), None) => level
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "Gemini thinking level must be a string".to_owned())
                .and_then(GeminiThinkingSelection::level),
            (None, Some(budget)) => budget
                .as_i64()
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| "Gemini thinking budget must be a signed 32-bit integer".to_owned())
                .and_then(GeminiThinkingSelection::budget),
            (None, None) => Err("Gemini thinking selection must contain one field".to_owned()),
            (Some(_), Some(_)) => {
                Err("Gemini thinking selection cannot contain both fields".to_owned())
            }
        }
    }
}

fn deserialize_present_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredModelLimits {
    context_tokens: Option<u64>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    source: String,
}

impl StoredModelLimits {
    fn from_model_limits(value: &ModelContextLimits) -> Self {
        Self {
            context_tokens: value.context_tokens(),
            input_tokens: value.input_tokens(),
            output_tokens: value.output_tokens(),
            source: match value.source() {
                ContextLimitSource::DirectoryObservation => "directory_observation",
                ContextLimitSource::ExplicitConfiguration => "explicit_configuration",
            }
            .to_owned(),
        }
    }

    fn decode(self) -> Result<ModelContextLimits, String> {
        let source = match self.source.as_str() {
            "directory_observation" => ContextLimitSource::DirectoryObservation,
            "explicit_configuration" => ContextLimitSource::ExplicitConfiguration,
            _ => return Err("invalid model limit source".to_owned()),
        };
        ModelContextLimits::new(
            self.context_tokens,
            self.input_tokens,
            self.output_tokens,
            source,
        )
        .map_err(|error| error.to_string())
    }
}

pub(crate) fn encode_descriptor(descriptor: &SessionDescriptor) -> Result<String, String> {
    let target = descriptor.provider_target();
    let account_profile = match target.account_profile() {
        AccountProfileIdentity::Anonymous => None,
        AccountProfileIdentity::Profile(profile) => Some(profile.as_str().to_owned()),
    };
    serde_json::to_string(&StoredSessionDescriptor {
        provider_kind: target.provider_kind().as_str().to_owned(),
        origin: target.endpoint().origin().to_owned(),
        base_path: target.endpoint().base_path().to_owned(),
        destination_fingerprint: target.endpoint().destination_fingerprint().to_owned(),
        account_profile,
        api_surface: target.api_surface().name().to_owned(),
        api_revision: target.api_surface().revision().to_owned(),
        model: target.model().as_str().to_owned(),
        collaboration_mode: descriptor.collaboration_mode(),
        reasoning_effort: descriptor.reasoning_effort().map(str::to_owned),
        service_tier: descriptor
            .service_tier()
            .map(|tier| tier.as_str().to_owned()),
        anthropic_speed: descriptor
            .anthropic_speed()
            .map(|speed| speed.as_str().to_owned()),
        anthropic_thinking: descriptor
            .anthropic_thinking()
            .map(StoredAnthropicThinking::from_selection),
        gemini_thinking: descriptor
            .gemini_thinking()
            .map(StoredGeminiThinking::from_selection),
        response_language: descriptor.response_language().map(str::to_owned),
        model_limits: descriptor
            .model_limits()
            .map(StoredModelLimits::from_model_limits),
        transport_options_fingerprint: target.transport_options_fingerprint().as_str().to_owned(),
        configuration_snapshot: descriptor.configuration_snapshot().to_owned(),
    })
    .map_err(|error| error.to_string())
}

pub(crate) fn decode_descriptor(encoded: &str) -> Result<SessionDescriptor, String> {
    let stored: StoredSessionDescriptor =
        serde_json::from_str(encoded).map_err(|error| error.to_string())?;
    let account_profile = match stored.account_profile {
        Some(profile) => AccountProfileIdentity::profile(profile),
        None => Ok(AccountProfileIdentity::Anonymous),
    }
    .map_err(|error| error.to_string())?;
    let target = ProviderTargetV1::new(
        ProviderKind::new(stored.provider_kind).map_err(|error| error.to_string())?,
        ProviderEndpointV1::new(
            stored.origin,
            stored.base_path,
            stored.destination_fingerprint,
        )
        .map_err(|error| error.to_string())?,
        account_profile,
        ProviderApiSurfaceV1::new(stored.api_surface, stored.api_revision)
            .map_err(|error| error.to_string())?,
        ProviderModelIdentity::new(stored.model).map_err(|error| error.to_string())?,
        ProviderTransportOptionsFingerprint::new(stored.transport_options_fingerprint)
            .map_err(|error| error.to_string())?,
    );
    Ok(
        SessionDescriptor::new(target, stored.configuration_snapshot)
            .map_err(|error| error.to_string())?
            .with_collaboration_mode(stored.collaboration_mode)
            .with_reasoning_effort(stored.reasoning_effort)
            .with_service_tier(
                stored
                    .service_tier
                    .map(ProviderServiceTier::new)
                    .transpose()
                    .map_err(|error| error.to_string())?,
            )
            .with_anthropic_speed(
                stored
                    .anthropic_speed
                    .map(ProviderSpeed::new)
                    .transpose()
                    .map_err(|error| error.to_string())?,
            )
            .with_anthropic_thinking(
                stored
                    .anthropic_thinking
                    .map(StoredAnthropicThinking::decode)
                    .transpose()?,
            )
            .with_gemini_thinking(
                stored
                    .gemini_thinking
                    .map(StoredGeminiThinking::decode)
                    .transpose()?,
            )
            .with_response_language(stored.response_language)
            .with_model_limits(
                stored
                    .model_limits
                    .map(StoredModelLimits::decode)
                    .transpose()?,
            ),
    )
}

pub(crate) fn workspace_binding(
    workspace_id: String,
    identity: Vec<u8>,
) -> Result<WorkspaceRootBindingV1, String> {
    Ok(WorkspaceRootBindingV1::new(
        WorkspaceId::new(workspace_id).map_err(|error| error.to_string())?,
        PlatformFileIdentityV1::new(identity).map_err(|error| error.to_string())?,
    ))
}
