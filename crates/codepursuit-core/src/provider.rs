use crate::ModelAttemptOutcome;
use sha2::{Digest, Sha256};
use std::error::Error;
use std::fmt;
use std::sync::Arc;

const MAX_PROVIDER_IDENTITY_BYTES: usize = 512;
const MAX_PROVIDER_DETAIL_BYTES: usize = 1_024;
const MAX_PROVIDER_DIAGNOSTIC_BYTES: usize = 128;
const MAX_PROVIDER_TOKEN_BYTES: usize = 64;
pub const MAX_PROVIDER_CONTINUATION_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidProviderContract {
    field: &'static str,
    reason: &'static str,
}

impl InvalidProviderContract {
    pub fn field(&self) -> &'static str {
        self.field
    }

    pub fn reason(&self) -> &'static str {
        self.reason
    }
}

impl fmt::Display for InvalidProviderContract {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "invalid Provider contract field {}: {}",
            self.field, self.reason
        )
    }
}

impl Error for InvalidProviderContract {}

/// Private, Provider-defined material for the original native request.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderContinuationInput(Arc<str>);

impl ProviderContinuationInput {
    pub fn new(value: String) -> Result<Self, InvalidProviderContract> {
        if value.is_empty() {
            return Err(InvalidProviderContract {
                field: "provider_continuation_input",
                reason: "must not be empty",
            });
        }
        if value.len() > MAX_PROVIDER_CONTINUATION_BYTES {
            return Err(InvalidProviderContract {
                field: "provider_continuation_input",
                reason: "exceeds its byte limit",
            });
        }
        Ok(Self(value.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ProviderContinuationInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderContinuationInput")
            .field("bytes", &self.0.len())
            .finish()
    }
}

/// Private, Provider-defined material for one completed native hop.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderContinuationCheckpoint(Arc<str>);

impl ProviderContinuationCheckpoint {
    pub fn new(value: String) -> Result<Self, InvalidProviderContract> {
        if value.is_empty() {
            return Err(InvalidProviderContract {
                field: "provider_continuation_checkpoint",
                reason: "must not be empty",
            });
        }
        if value.len() > MAX_PROVIDER_CONTINUATION_BYTES {
            return Err(InvalidProviderContract {
                field: "provider_continuation_checkpoint",
                reason: "exceeds its byte limit",
            });
        }
        Ok(Self(value.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ProviderContinuationCheckpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderContinuationCheckpoint")
            .field("bytes", &self.0.len())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderContinuationOffer {
    pub original_input: Option<ProviderContinuationInput>,
    pub checkpoint: ProviderContinuationCheckpoint,
}

#[cfg(test)]
mod continuation_tests {
    use super::*;

    #[test]
    fn opaque_continuations_bound_utf8_and_redact_debug() {
        assert!(ProviderContinuationInput::new(String::new()).is_err());
        assert!(ProviderContinuationCheckpoint::new(String::new()).is_err());
        let value = "é".repeat(MAX_PROVIDER_CONTINUATION_BYTES / 2);
        let input = ProviderContinuationInput::new(value.clone()).unwrap();
        let checkpoint = ProviderContinuationCheckpoint::new(value.clone()).unwrap();
        assert_eq!(input.as_str().len(), MAX_PROVIDER_CONTINUATION_BYTES);
        assert_eq!(checkpoint.as_str(), value.as_str());
        assert!(Arc::ptr_eq(&input.0, &input.clone().0));
        assert!(Arc::ptr_eq(&checkpoint.0, &checkpoint.clone().0));
        assert!(!format!("{input:?} {checkpoint:?}").contains('é'));
        let too_large = format!("{value}x");
        assert!(ProviderContinuationInput::new(too_large.clone()).is_err());
        assert!(ProviderContinuationCheckpoint::new(too_large).is_err());
    }

    #[test]
    fn connection_digest_tracks_the_full_connection_independently_of_model() {
        let target = ProviderTargetV1::new(
            ProviderKind::new("provider").unwrap(),
            ProviderEndpointV1::new("https://service", "/private", "route").unwrap(),
            AccountProfileIdentity::profile("anonymous").unwrap(),
            ProviderApiSurfaceV1::new("messages", "v1").unwrap(),
            ProviderModelIdentity::new("model-a").unwrap(),
            ProviderTransportOptionsFingerprint::new("options").unwrap(),
        );
        let other_model = target.with_model(ProviderModelIdentity::new("model-b").unwrap());
        assert!(target.same_connection(&other_model));
        assert_eq!(target.connection_digest(), other_model.connection_digest());

        let changes: &[fn(&mut ProviderTargetV1)] = &[
            |t| t.provider_kind = ProviderKind::new("other").unwrap(),
            |t| t.endpoint.origin = "https://other".into(),
            |t| t.endpoint.base_path = "/other".into(),
            |t| t.endpoint.destination_fingerprint = "other".into(),
            |t| t.account_profile = AccountProfileIdentity::Anonymous,
            |t| t.account_profile = AccountProfileIdentity::profile("other").unwrap(),
            |t| t.api_surface.name = "other".into(),
            |t| t.api_surface.revision = "v2".into(),
            |t| {
                t.transport_options_fingerprint =
                    ProviderTransportOptionsFingerprint::new("other").unwrap()
            },
            // The concatenated path and destination stay identical.
            |t| {
                t.endpoint =
                    ProviderEndpointV1::new("https://service", "/privat", "eroute").unwrap()
            },
        ];
        for change in changes {
            let mut other = target.clone();
            change(&mut other);
            assert!(!target.same_connection(&other));
            assert_ne!(target.connection_digest(), other.connection_digest());
        }
    }
}

fn validated_text(
    value: impl Into<String>,
    field: &'static str,
    max_bytes: usize,
) -> Result<String, InvalidProviderContract> {
    let value = value.into();
    if value.trim().is_empty() {
        return Err(InvalidProviderContract {
            field,
            reason: "must not be empty",
        });
    }
    if value.len() > max_bytes {
        return Err(InvalidProviderContract {
            field,
            reason: "exceeds its byte limit",
        });
    }
    Ok(value)
}

macro_rules! provider_identity {
    ($name:ident, $field:literal) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, InvalidProviderContract> {
                Ok(Self(validated_text(
                    value,
                    $field,
                    MAX_PROVIDER_IDENTITY_BYTES,
                )?))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
    };
}

provider_identity!(ProviderKind, "provider_kind");
provider_identity!(ProviderModelIdentity, "model_identity");
provider_identity!(
    ProviderTransportOptionsFingerprint,
    "transport_options_fingerprint"
);

fn validated_provider_token(
    value: impl Into<String>,
    field: &'static str,
) -> Result<String, InvalidProviderContract> {
    let value = value.into();
    if value.is_empty() || value.len() > MAX_PROVIDER_TOKEN_BYTES {
        return Err(InvalidProviderContract {
            field,
            reason: "must contain 1 to 64 ASCII characters",
        });
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(InvalidProviderContract {
            field,
            reason: "must contain only ASCII letters, digits, underscores, or hyphens",
        });
    }
    Ok(value)
}

/// A bounded Provider service tier token, preserved exactly as supplied.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProviderServiceTier(String);

impl ProviderServiceTier {
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidProviderContract> {
        Ok(Self(validated_provider_token(
            value,
            "provider_service_tier",
        )?))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A bounded Provider speed token, preserved exactly as supplied.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProviderSpeed(String);

impl ProviderSpeed {
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidProviderContract> {
        Ok(Self(validated_provider_token(value, "provider_speed")?))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ProviderProfileIdentity(String);

impl ProviderProfileIdentity {
    fn new(value: impl Into<String>) -> Result<Self, InvalidProviderContract> {
        Ok(Self(validated_text(
            value,
            "account_profile_identity",
            MAX_PROVIDER_IDENTITY_BYTES,
        )?))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ProviderProfileIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ProviderProfileIdentity(<redacted>)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AccountProfileIdentity {
    Anonymous,
    Profile(ProviderProfileIdentity),
}

impl AccountProfileIdentity {
    pub fn profile(value: impl Into<String>) -> Result<Self, InvalidProviderContract> {
        Ok(Self::Profile(ProviderProfileIdentity::new(value)?))
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ProviderEndpointV1 {
    origin: String,
    base_path: String,
    destination_fingerprint: String,
}

impl ProviderEndpointV1 {
    pub fn new(
        origin: impl Into<String>,
        base_path: impl Into<String>,
        destination_fingerprint: impl Into<String>,
    ) -> Result<Self, InvalidProviderContract> {
        Ok(Self {
            origin: validated_text(
                origin,
                "provider_endpoint.origin",
                MAX_PROVIDER_IDENTITY_BYTES,
            )?,
            base_path: validated_text(
                base_path,
                "provider_endpoint.base_path",
                MAX_PROVIDER_IDENTITY_BYTES,
            )?,
            destination_fingerprint: validated_text(
                destination_fingerprint,
                "provider_endpoint.destination_fingerprint",
                MAX_PROVIDER_IDENTITY_BYTES,
            )?,
        })
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn base_path(&self) -> &str {
        &self.base_path
    }

    pub fn destination_fingerprint(&self) -> &str {
        &self.destination_fingerprint
    }

    /// A short identifier for comparing diagnostics. Routing and authorization
    /// use the full endpoint, including the private path and destination label.
    pub fn display_fingerprint(&self) -> String {
        let mut hash = Sha256::new();
        for part in [&self.origin, &self.base_path, &self.destination_fingerprint] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part.as_bytes());
        }
        let digest = format!("{:x}", hash.finalize());
        format!("endpoint-{}", &digest[..16])
    }
}

impl fmt::Debug for ProviderEndpointV1 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("ProviderEndpointV1")
            .field(&self.display_fingerprint())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProviderApiSurfaceV1 {
    name: String,
    revision: String,
}

impl ProviderApiSurfaceV1 {
    pub fn new(
        name: impl Into<String>,
        revision: impl Into<String>,
    ) -> Result<Self, InvalidProviderContract> {
        Ok(Self {
            name: validated_text(
                name,
                "provider_api_surface.name",
                MAX_PROVIDER_IDENTITY_BYTES,
            )?,
            revision: validated_text(
                revision,
                "provider_api_surface.revision",
                MAX_PROVIDER_IDENTITY_BYTES,
            )?,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn revision(&self) -> &str {
        &self.revision
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProviderTargetV1 {
    provider_kind: ProviderKind,
    endpoint: ProviderEndpointV1,
    account_profile: AccountProfileIdentity,
    api_surface: ProviderApiSurfaceV1,
    model: ProviderModelIdentity,
    transport_options_fingerprint: ProviderTransportOptionsFingerprint,
}

impl ProviderTargetV1 {
    pub fn new(
        provider_kind: ProviderKind,
        endpoint: ProviderEndpointV1,
        account_profile: AccountProfileIdentity,
        api_surface: ProviderApiSurfaceV1,
        model: ProviderModelIdentity,
        transport_options_fingerprint: ProviderTransportOptionsFingerprint,
    ) -> Self {
        Self {
            provider_kind,
            endpoint,
            account_profile,
            api_surface,
            model,
            transport_options_fingerprint,
        }
    }

    pub fn schema_version(&self) -> u16 {
        1
    }

    pub fn provider_kind(&self) -> &ProviderKind {
        &self.provider_kind
    }

    pub fn endpoint(&self) -> &ProviderEndpointV1 {
        &self.endpoint
    }

    pub fn account_profile(&self) -> &AccountProfileIdentity {
        &self.account_profile
    }

    pub fn api_surface(&self) -> &ProviderApiSurfaceV1 {
        &self.api_surface
    }

    pub fn model(&self) -> &ProviderModelIdentity {
        &self.model
    }

    pub fn with_model(&self, model: ProviderModelIdentity) -> Self {
        Self {
            provider_kind: self.provider_kind.clone(),
            endpoint: self.endpoint.clone(),
            account_profile: self.account_profile.clone(),
            api_surface: self.api_surface.clone(),
            model,
            transport_options_fingerprint: self.transport_options_fingerprint.clone(),
        }
    }

    pub fn same_connection(&self, other: &Self) -> bool {
        self.provider_kind == other.provider_kind
            && self.endpoint == other.endpoint
            && self.account_profile == other.account_profile
            && self.api_surface == other.api_surface
            && self.transport_options_fingerprint == other.transport_options_fingerprint
    }

    /// Stable digest of the fields compared by `same_connection`. Continuations
    /// carry the model separately so a model switch preserves connection identity.
    pub fn connection_digest(&self) -> [u8; 32] {
        let (account_kind, profile) = match &self.account_profile {
            AccountProfileIdentity::Anonymous => ("anonymous", ""),
            AccountProfileIdentity::Profile(profile) => ("profile", profile.as_str()),
        };
        let mut hash = Sha256::new();
        for field in [
            "codepursuit-provider-connection-v1",
            self.provider_kind.as_str(),
            self.endpoint.origin(),
            self.endpoint.base_path(),
            self.endpoint.destination_fingerprint(),
            account_kind,
            profile,
            self.api_surface.name(),
            self.api_surface.revision(),
            self.transport_options_fingerprint.as_str(),
        ] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
        }
        hash.finalize().into()
    }

    pub fn transport_options_fingerprint(&self) -> &ProviderTransportOptionsFingerprint {
        &self.transport_options_fingerprint
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedProviderText(String);

impl BoundedProviderText {
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidProviderContract> {
        Ok(Self(validated_text(
            value,
            "provider_detail",
            MAX_PROVIDER_DETAIL_BYTES,
        )?))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageSource {
    ProviderReported,
    LocalEstimate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageFinality {
    Provisional,
    Final,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderUsage {
    source: UsageSource,
    finality: UsageFinality,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

impl ProviderUsage {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        source: UsageSource,
        finality: UsageFinality,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cached_input_tokens: Option<u64>,
        reasoning_tokens: Option<u64>,
        total_tokens: Option<u64>,
    ) -> Result<Self, InvalidProviderContract> {
        if source == UsageSource::LocalEstimate && finality == UsageFinality::Final {
            return Err(InvalidProviderContract {
                field: "provider_usage.finality",
                reason: "a local estimate cannot be provider-final",
            });
        }
        if [
            input_tokens,
            output_tokens,
            cached_input_tokens,
            reasoning_tokens,
            total_tokens,
        ]
        .into_iter()
        .all(|value| value.is_none())
        {
            return Err(InvalidProviderContract {
                field: "provider_usage",
                reason: "must contain at least one observed counter",
            });
        }
        if let (Some(input), Some(output), Some(total)) =
            (input_tokens, output_tokens, total_tokens)
            && input.checked_add(output).is_none_or(|sum| sum > total)
        {
            return Err(InvalidProviderContract {
                field: "provider_usage.total_tokens",
                reason: "is smaller than input plus output tokens",
            });
        }
        Ok(Self {
            source,
            finality,
            input_tokens,
            output_tokens,
            cached_input_tokens,
            cache_creation_input_tokens: None,
            reasoning_tokens,
            total_tokens,
        })
    }

    pub fn with_cache_creation_input_tokens(
        mut self,
        cache_creation_input_tokens: Option<u64>,
    ) -> Result<Self, InvalidProviderContract> {
        if let Some(creation) = cache_creation_input_tokens {
            let cache_total = creation
                .checked_add(self.cached_input_tokens.unwrap_or(0))
                .ok_or(InvalidProviderContract {
                    field: "provider_usage.cache_creation_input_tokens",
                    reason: "overflows when added to cached input tokens",
                })?;
            if self.input_tokens.is_some_and(|input| cache_total > input) {
                return Err(InvalidProviderContract {
                    field: "provider_usage.cache_creation_input_tokens",
                    reason: "exceeds input tokens together with cached input tokens",
                });
            }
        }
        self.cache_creation_input_tokens = cache_creation_input_tokens;
        Ok(self)
    }

    pub fn source(&self) -> UsageSource {
        self.source
    }

    pub fn finality(&self) -> UsageFinality {
        self.finality
    }

    pub fn input_tokens(&self) -> Option<u64> {
        self.input_tokens
    }

    pub fn output_tokens(&self) -> Option<u64> {
        self.output_tokens
    }

    pub fn cached_input_tokens(&self) -> Option<u64> {
        self.cached_input_tokens
    }

    pub fn cache_creation_input_tokens(&self) -> Option<u64> {
        self.cache_creation_input_tokens
    }

    pub fn reasoning_tokens(&self) -> Option<u64> {
        self.reasoning_tokens
    }

    pub fn total_tokens(&self) -> Option<u64> {
        self.total_tokens
    }
}

#[cfg(test)]
mod usage_tests {
    use super::{ProviderUsage, UsageFinality, UsageSource};

    fn usage(input: Option<u64>, cached: Option<u64>) -> ProviderUsage {
        ProviderUsage::new(
            UsageSource::ProviderReported,
            UsageFinality::Final,
            input,
            None,
            cached,
            None,
            None,
        )
        .unwrap()
    }

    #[test]
    fn cache_creation_preserves_missing_zero_and_existing_totals() {
        let original = ProviderUsage::new(
            UsageSource::ProviderReported,
            UsageFinality::Final,
            Some(23),
            Some(8),
            Some(4),
            None,
            Some(31),
        )
        .unwrap();
        assert_eq!(original.cache_creation_input_tokens(), None);

        let observed = original.with_cache_creation_input_tokens(Some(2)).unwrap();
        assert_eq!(observed.cache_creation_input_tokens(), Some(2));
        assert_eq!(observed.input_tokens(), Some(23));
        assert_eq!(observed.cached_input_tokens(), Some(4));
        assert_eq!(observed.output_tokens(), Some(8));
        assert_eq!(observed.total_tokens(), Some(31));

        let zero = observed.with_cache_creation_input_tokens(Some(0)).unwrap();
        assert_eq!(zero.cache_creation_input_tokens(), Some(0));
        assert_eq!(
            zero.with_cache_creation_input_tokens(None)
                .unwrap()
                .cache_creation_input_tokens(),
            None
        );

        let legacy = usage(Some(5), Some(6));
        assert_eq!(
            legacy
                .clone()
                .with_cache_creation_input_tokens(None)
                .unwrap(),
            legacy
        );
        assert!(legacy.with_cache_creation_input_tokens(Some(0)).is_err());
    }

    #[test]
    fn cache_creation_validates_known_input_and_checked_sum() {
        for (input, cached, creation) in [
            (Some(5), None, 6),
            (Some(5), Some(4), 2),
            (Some(5), Some(6), 0),
        ] {
            let error = usage(input, cached)
                .with_cache_creation_input_tokens(Some(creation))
                .unwrap_err();
            assert_eq!(error.field(), "provider_usage.cache_creation_input_tokens");
            assert_eq!(
                error.reason(),
                "exceeds input tokens together with cached input tokens"
            );
        }

        let overflow = usage(None, Some(u64::MAX))
            .with_cache_creation_input_tokens(Some(1))
            .unwrap_err();
        assert_eq!(
            overflow.reason(),
            "overflows when added to cached input tokens"
        );
        assert!(
            usage(Some(5), Some(4))
                .with_cache_creation_input_tokens(Some(1))
                .is_ok()
        );
        assert!(
            usage(None, Some(u64::MAX))
                .with_cache_creation_input_tokens(Some(0))
                .is_ok()
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFailureClass {
    Transport,
    Authentication,
    RateLimit,
    QuotaOrBilling,
    Overload,
    InvalidRequest,
    ContentOrSafetyFilter,
    UnsupportedCapability,
    ProviderError,
}

/// Provider evidence that this failure may be considered for a new attempt.
/// A missing deadline leaves the delay to the owner; a present deadline is
/// the earliest permitted dispatch time in milliseconds since the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderRetryAdvice {
    not_before_unix_ms: Option<u64>,
}

impl ProviderRetryAdvice {
    pub fn new(not_before_unix_ms: Option<u64>) -> Self {
        Self { not_before_unix_ms }
    }

    pub fn not_before_unix_ms(&self) -> Option<u64> {
        self.not_before_unix_ms
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeProviderError {
    class: ProviderFailureClass,
    code: BoundedProviderText,
    message: BoundedProviderText,
    retry_advice: Option<ProviderRetryAdvice>,
}

impl SafeProviderError {
    pub fn new(
        class: ProviderFailureClass,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Result<Self, InvalidProviderContract> {
        Ok(Self {
            class,
            code: BoundedProviderText::new(code)?,
            message: BoundedProviderText::new(message)?,
            retry_advice: None,
        })
    }

    pub fn with_retry_advice(mut self, advice: ProviderRetryAdvice) -> Self {
        self.retry_advice = Some(advice);
        self
    }

    pub fn retry_advice(&self) -> Option<&ProviderRetryAdvice> {
        self.retry_advice.as_ref()
    }

    pub fn class(&self) -> ProviderFailureClass {
        self.class
    }

    pub fn code(&self) -> &str {
        self.code.as_str()
    }

    pub fn message(&self) -> &str {
        self.message.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderTerminalCause {
    Incomplete(BoundedProviderText),
    Refusal(BoundedProviderText),
    Failure(SafeProviderError),
    NotDispatched,
    ProviderConfirmedCancellation,
    AbnormalEof,
    LocalTransportAbort,
    UnconfirmedCancellation,
    UnknownLifecycle(BoundedProviderText),
}

/// Model identities for a single request, independent of token usage.
/// A missing report leaves the serving model unknown.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderRequestModels {
    requested: ProviderModelIdentity,
    reported: Option<ProviderModelIdentity>,
}

impl ProviderRequestModels {
    pub fn new(requested: ProviderModelIdentity, reported: Option<ProviderModelIdentity>) -> Self {
        Self {
            requested,
            reported,
        }
    }

    pub fn requested(&self) -> &ProviderModelIdentity {
        &self.requested
    }

    pub fn reported(&self) -> Option<&ProviderModelIdentity> {
        self.reported.as_ref()
    }
}

impl fmt::Debug for ProviderRequestModels {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderRequestModels")
            .field("has_reported_model", &self.reported.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderTerminal {
    outcome: ModelAttemptOutcome,
    cause: Option<Box<ProviderTerminalCause>>,
    service_tier: Option<ProviderServiceTier>,
    speed: Option<ProviderSpeed>,
    models: Option<Arc<ProviderRequestModels>>,
}

impl ProviderTerminal {
    pub fn completed() -> Self {
        Self {
            outcome: ModelAttemptOutcome::Completed,
            cause: None,
            service_tier: None,
            speed: None,
            models: None,
        }
    }

    pub fn incomplete(reason: impl Into<String>) -> Result<Self, InvalidProviderContract> {
        Ok(Self {
            outcome: ModelAttemptOutcome::Incomplete,
            cause: Some(Box::new(ProviderTerminalCause::Incomplete(
                BoundedProviderText::new(reason)?,
            ))),
            service_tier: None,
            speed: None,
            models: None,
        })
    }

    pub fn refused(reason: impl Into<String>) -> Result<Self, InvalidProviderContract> {
        Ok(Self {
            outcome: ModelAttemptOutcome::Refused,
            cause: Some(Box::new(ProviderTerminalCause::Refusal(
                BoundedProviderText::new(reason)?,
            ))),
            service_tier: None,
            speed: None,
            models: None,
        })
    }

    pub fn failed(error: SafeProviderError) -> Self {
        Self {
            outcome: ModelAttemptOutcome::Failed,
            cause: Some(Box::new(ProviderTerminalCause::Failure(error))),
            service_tier: None,
            speed: None,
            models: None,
        }
    }

    pub fn provider_confirmed_cancelled() -> Self {
        Self {
            outcome: ModelAttemptOutcome::Cancelled,
            cause: Some(Box::new(
                ProviderTerminalCause::ProviderConfirmedCancellation,
            )),
            service_tier: None,
            speed: None,
            models: None,
        }
    }

    pub fn not_dispatched() -> Self {
        Self {
            outcome: ModelAttemptOutcome::Cancelled,
            cause: Some(Box::new(ProviderTerminalCause::NotDispatched)),
            service_tier: None,
            speed: None,
            models: None,
        }
    }

    pub fn abnormal_eof() -> Self {
        Self {
            outcome: ModelAttemptOutcome::OutcomeUnknown,
            cause: Some(Box::new(ProviderTerminalCause::AbnormalEof)),
            service_tier: None,
            speed: None,
            models: None,
        }
    }

    pub fn local_transport_abort() -> Self {
        Self {
            outcome: ModelAttemptOutcome::OutcomeUnknown,
            cause: Some(Box::new(ProviderTerminalCause::LocalTransportAbort)),
            service_tier: None,
            speed: None,
            models: None,
        }
    }

    pub fn unconfirmed_cancellation() -> Self {
        Self {
            outcome: ModelAttemptOutcome::OutcomeUnknown,
            cause: Some(Box::new(ProviderTerminalCause::UnconfirmedCancellation)),
            service_tier: None,
            speed: None,
            models: None,
        }
    }

    pub fn unknown_lifecycle(reason: impl Into<String>) -> Result<Self, InvalidProviderContract> {
        Ok(Self {
            outcome: ModelAttemptOutcome::OutcomeUnknown,
            cause: Some(Box::new(ProviderTerminalCause::UnknownLifecycle(
                BoundedProviderText::new(reason)?,
            ))),
            service_tier: None,
            speed: None,
            models: None,
        })
    }

    pub fn with_service_tier(mut self, service_tier: ProviderServiceTier) -> Self {
        self.service_tier = Some(service_tier);
        self
    }

    pub fn with_speed(mut self, speed: ProviderSpeed) -> Self {
        self.speed = Some(speed);
        self
    }

    pub fn with_models(mut self, models: ProviderRequestModels) -> Self {
        self.models = Some(Arc::new(models));
        self
    }

    pub fn models(&self) -> Option<&ProviderRequestModels> {
        self.models.as_deref()
    }

    pub fn outcome(&self) -> ModelAttemptOutcome {
        self.outcome
    }

    pub fn cause(&self) -> Option<&ProviderTerminalCause> {
        self.cause.as_deref()
    }

    pub fn service_tier(&self) -> Option<&ProviderServiceTier> {
        self.service_tier.as_ref()
    }

    pub fn speed(&self) -> Option<&ProviderSpeed> {
        self.speed.as_ref()
    }
}

#[cfg(test)]
mod service_tier_tests {
    use super::*;

    #[test]
    fn service_tier_tokens_preserve_valid_values_and_reject_invalid_inputs() {
        for value in ["a", "Fast_9-future", "_", "-"] {
            let tier = ProviderServiceTier::new(value).unwrap();
            assert_eq!(tier.as_str(), value);
        }
        let maximum = "a".repeat(64);
        assert_eq!(
            ProviderServiceTier::new(maximum.as_str()).unwrap().as_str(),
            maximum
        );

        for value in ["", " ", "has space", "fast/slow", "a.b", "é", "a\n"] {
            let error = ProviderServiceTier::new(value).unwrap_err();
            assert_eq!(error.field(), "provider_service_tier", "{value:?}");
        }
        assert!(ProviderServiceTier::new("a".repeat(65)).is_err());
    }

    #[test]
    fn terminal_service_tier_preserves_outcome_and_cause() {
        let terminals = [
            ProviderTerminal::completed(),
            ProviderTerminal::incomplete("output limit").unwrap(),
            ProviderTerminal::refused("policy").unwrap(),
            ProviderTerminal::failed(
                SafeProviderError::new(ProviderFailureClass::Overload, "503", "unavailable")
                    .unwrap(),
            ),
            ProviderTerminal::provider_confirmed_cancelled(),
            ProviderTerminal::not_dispatched(),
            ProviderTerminal::abnormal_eof(),
            ProviderTerminal::local_transport_abort(),
            ProviderTerminal::unconfirmed_cancellation(),
            ProviderTerminal::unknown_lifecycle("future state").unwrap(),
        ];
        for terminal in terminals {
            assert_eq!(terminal.service_tier(), None);
            let observed = terminal
                .clone()
                .with_service_tier(ProviderServiceTier::new("future_Tier-9").unwrap());
            assert_eq!(observed.outcome(), terminal.outcome());
            assert_eq!(observed.cause(), terminal.cause());
            assert_eq!(observed.service_tier().unwrap().as_str(), "future_Tier-9");
        }
    }
}

#[cfg(test)]
mod speed_tests {
    use super::*;

    #[test]
    fn speed_tokens_preserve_valid_values_and_reject_invalid_inputs() {
        for value in ["a", "standard", "fast", "Future_9-speed", "_", "-"] {
            let speed = ProviderSpeed::new(value).unwrap();
            assert_eq!(speed.as_str(), value);
        }
        let maximum = "a".repeat(64);
        assert_eq!(
            ProviderSpeed::new(maximum.as_str()).unwrap().as_str(),
            maximum
        );

        for value in ["", " ", "has space", "fast/slow", "a.b", "é", "a\n", "\0"] {
            let error = ProviderSpeed::new(value).unwrap_err();
            assert_eq!(error.field(), "provider_speed", "{value:?}");
        }
        let error = ProviderSpeed::new("a".repeat(65)).unwrap_err();
        assert_eq!(error.field(), "provider_speed");
    }

    #[test]
    fn terminal_speed_and_service_tier_preserve_each_other_and_terminal_facts() {
        let terminals = [
            ProviderTerminal::completed(),
            ProviderTerminal::incomplete("output limit").unwrap(),
            ProviderTerminal::refused("policy").unwrap(),
            ProviderTerminal::failed(
                SafeProviderError::new(ProviderFailureClass::Overload, "503", "unavailable")
                    .unwrap(),
            ),
            ProviderTerminal::provider_confirmed_cancelled(),
            ProviderTerminal::not_dispatched(),
            ProviderTerminal::abnormal_eof(),
            ProviderTerminal::local_transport_abort(),
            ProviderTerminal::unconfirmed_cancellation(),
            ProviderTerminal::unknown_lifecycle("future state").unwrap(),
        ];
        for terminal in terminals {
            assert_eq!(terminal.speed(), None);
            assert_eq!(terminal.models(), None);
            assert_eq!(terminal.service_tier(), None);
            let tier = ProviderServiceTier::new("priority").unwrap();
            let speed = ProviderSpeed::new("Future_9-speed").unwrap();
            let with_tier = terminal.clone().with_service_tier(tier.clone());
            assert_eq!(with_tier.speed(), None);
            let with_speed = terminal.clone().with_speed(speed.clone());
            assert_eq!(with_speed.service_tier(), None);
            let observed = with_tier.with_speed(speed.clone());
            assert_eq!(observed, with_speed.with_service_tier(tier));
            assert_eq!(observed.outcome(), terminal.outcome());
            assert_eq!(observed.cause(), terminal.cause());
            assert_eq!(observed.speed(), Some(&speed));
            assert_eq!(observed.service_tier().unwrap().as_str(), "priority");
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderDiagnosticDisposition {
    Informational,
    IgnoredOptional,
    RejectedUnsafe,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProviderDiagnostic {
    event_type: String,
    disposition: ProviderDiagnosticDisposition,
}

impl ProviderDiagnostic {
    pub fn new(
        event_type: impl Into<String>,
        disposition: ProviderDiagnosticDisposition,
    ) -> Result<Self, InvalidProviderContract> {
        Ok(Self {
            event_type: validated_text(
                event_type,
                "provider_diagnostic.event_type",
                MAX_PROVIDER_DIAGNOSTIC_BYTES,
            )?,
            disposition,
        })
    }

    pub fn event_type(&self) -> &str {
        &self.event_type
    }

    pub fn disposition(&self) -> ProviderDiagnosticDisposition {
        self.disposition
    }
}
