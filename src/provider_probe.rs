use crate::{BUILTIN_TOOL_SCHEMA_VERSION, ProductConfig, ProductError};
use codepursuit_core::{
    BUILTIN_TOOL_PRINCIPAL_ID_V1, ContextCompiler, EffectRecovery, ModelAttemptOutcome,
    PlannedEffect, ProviderDiagnosticDisposition, ProviderEvent, ProviderFailureClass,
    ProviderPort, ProviderRequest, ProviderTargetV1, ProviderTerminalCause, RuntimePortError,
    RuntimePortErrorKind, SemanticLedgerEntry, TASK_PLAN_OPERATION, ToolIntent, ToolPrincipal,
    ToolPrincipalKind, TurnInputSource, UsageFinality, UsageSource,
};
use codepursuit_protocol::{
    CanonicalToolOutcome, ContextEpoch, EffectId, EffectOutcome, EffectToolOutcome, ModelAttemptId,
    ToolResult, ToolResultInjectionBoundary, ToolResultSensitivity, TurnId, WorkspaceId,
};
use codepursuit_providers::{HttpProviderPort, ProviderEndpointPolicy, validate_provider_endpoint};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

mod image;
mod native;

pub const PROVIDER_PROBE_SCHEMA_VERSION: u16 = 1;

const BASIC_CHECK: &str = "basic_completion";
const TOOL_CHECK: &str = "complete_tool_proposal";
const CONTINUATION_CHECK: &str = "canonical_replay_continuation";
const USAGE_CHECK: &str = "provider_usage";
const TERMINAL_CHECK: &str = "terminal_classification";
const ERROR_CHECK: &str = "error_classification";
// A completed response and a canonical replay do not independently exercise these.
const OPTIONAL_CHECKS: [&str; 5] = [
    "native_continuation",
    "cancellation",
    "streaming_text",
    "image_input",
    "thinking_configuration",
];

const BASIC_PROMPT: &str =
    "Reply with a short confirmation that the CodePursuit Provider probe is ready.";
const TOOL_STEP_DESCRIPTION: &str = "provider probe";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProbeEvidenceClass {
    NotRun,
    Fixture,
    LiveProbe,
}

impl ProviderProbeEvidenceClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRun => "not_run",
            Self::Fixture => "fixture",
            Self::LiveProbe => "live_probe",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProbeVerification {
    Passed,
    Failed,
    VerificationBlocked,
}

impl ProviderProbeVerification {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::VerificationBlocked => "verification_blocked",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProbeCheckStatus {
    Passed,
    Failed,
    NotRun,
    Unsupported,
}

impl ProviderProbeCheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::NotRun => "not_run",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProbeTerminalOutcome {
    Completed,
    Incomplete,
    Refused,
    Failed,
    Cancelled,
    OutcomeUnknown,
}

impl ProviderProbeTerminalOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Incomplete => "incomplete",
            Self::Refused => "refused",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
}

impl From<ModelAttemptOutcome> for ProviderProbeTerminalOutcome {
    fn from(outcome: ModelAttemptOutcome) -> Self {
        match outcome {
            ModelAttemptOutcome::Completed => Self::Completed,
            ModelAttemptOutcome::Incomplete => Self::Incomplete,
            ModelAttemptOutcome::Refused => Self::Refused,
            ModelAttemptOutcome::Failed => Self::Failed,
            ModelAttemptOutcome::Cancelled => Self::Cancelled,
            ModelAttemptOutcome::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProbeFailureClass {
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

impl ProviderProbeFailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Transport => "transport",
            Self::Authentication => "authentication",
            Self::RateLimit => "rate_limit",
            Self::QuotaOrBilling => "quota_or_billing",
            Self::Overload => "overload",
            Self::InvalidRequest => "invalid_request",
            Self::ContentOrSafetyFilter => "content_or_safety_filter",
            Self::UnsupportedCapability => "unsupported_capability",
            Self::ProviderError => "provider_error",
        }
    }
}

impl From<ProviderFailureClass> for ProviderProbeFailureClass {
    fn from(class: ProviderFailureClass) -> Self {
        match class {
            ProviderFailureClass::Transport => Self::Transport,
            ProviderFailureClass::Authentication => Self::Authentication,
            ProviderFailureClass::RateLimit => Self::RateLimit,
            ProviderFailureClass::QuotaOrBilling => Self::QuotaOrBilling,
            ProviderFailureClass::Overload => Self::Overload,
            ProviderFailureClass::InvalidRequest => Self::InvalidRequest,
            ProviderFailureClass::ContentOrSafetyFilter => Self::ContentOrSafetyFilter,
            ProviderFailureClass::UnsupportedCapability => Self::UnsupportedCapability,
            ProviderFailureClass::ProviderError => Self::ProviderError,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderProbeTarget {
    pub schema_version: u16,
    pub provider_kind: String,
    pub origin: String,
    pub base_path: String,
    pub destination_fingerprint: String,
    pub account_profile_identity: String,
    pub api_surface: String,
    pub api_revision: String,
    pub model: String,
    pub transport_options_fingerprint: String,
}

impl From<&ProviderTargetV1> for ProviderProbeTarget {
    fn from(target: &ProviderTargetV1) -> Self {
        Self {
            schema_version: target.schema_version(),
            provider_kind: target.provider_kind().as_str().to_owned(),
            origin: target.endpoint().origin().to_owned(),
            base_path: "<redacted>".to_owned(),
            destination_fingerprint: target.endpoint().display_fingerprint(),
            account_profile_identity: crate::model_settings::account_profile_label(
                target.account_profile(),
            ),
            api_surface: target.api_surface().name().to_owned(),
            api_revision: target.api_surface().revision().to_owned(),
            model: target.model().as_str().to_owned(),
            transport_options_fingerprint: target
                .transport_options_fingerprint()
                .as_str()
                .to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderProbeCheck {
    pub name: &'static str,
    pub status: ProviderProbeCheckStatus,
    pub terminal: Option<ProviderProbeTerminalOutcome>,
    pub failure_class: Option<ProviderProbeFailureClass>,
    pub provider_final_usage_observed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderProbeReport {
    pub schema_version: u16,
    pub observed_at_unix_ms: u64,
    pub evidence_class: ProviderProbeEvidenceClass,
    pub verification: ProviderProbeVerification,
    pub target: ProviderProbeTarget,
    pub checks: Vec<ProviderProbeCheck>,
}

impl ProviderProbeReport {
    pub fn passed(&self) -> bool {
        self.verification == ProviderProbeVerification::Passed
    }

    fn record(&mut self, check: ProviderProbeCheck) {
        let row = self
            .checks
            .iter_mut()
            .find(|row| row.name == check.name)
            .expect("every optional check has a row");
        *row = check;
    }
}

pub fn verification_blocked_provider_probe(config: &ProductConfig) -> ProviderProbeReport {
    blocked_report(config.provider_target(), unix_milliseconds())
}

fn blocked_report(target: &ProviderTargetV1, observed_at_unix_ms: u64) -> ProviderProbeReport {
    ProviderProbeReport {
        schema_version: PROVIDER_PROBE_SCHEMA_VERSION,
        observed_at_unix_ms,
        evidence_class: ProviderProbeEvidenceClass::NotRun,
        verification: ProviderProbeVerification::VerificationBlocked,
        target: ProviderProbeTarget::from(target),
        checks: [
            BASIC_CHECK,
            TOOL_CHECK,
            CONTINUATION_CHECK,
            USAGE_CHECK,
            TERMINAL_CHECK,
            ERROR_CHECK,
        ]
        .into_iter()
        .chain(OPTIONAL_CHECKS)
        .map(not_run)
        .collect(),
    }
}

pub fn probe_configured_provider(
    config: &ProductConfig,
) -> Result<ProviderProbeReport, ProductError> {
    configured_probe(config, false)
}

/// Explicitly opt in to up to three additional billable requests.
pub fn probe_extended_provider(
    config: &ProductConfig,
) -> Result<ProviderProbeReport, ProductError> {
    configured_probe(config, true)
}

fn configured_probe(
    config: &ProductConfig,
    extended: bool,
) -> Result<ProviderProbeReport, ProductError> {
    let (mut provider, mut error_provider) = config.provider_probe_ports()?;
    let mut sample = None;
    let mut report = run_probe(
        config.provider_target(),
        &mut provider,
        &mut error_provider,
        ProviderProbeEvidenceClass::LiveProbe,
        unix_milliseconds(),
        |provider, request| {
            let attempt = request.attempt_id().clone();
            let mut first = None;
            let send = if extended {
                HttpProviderPort::send_extended_probe
            } else {
                HttpProviderPort::send_with_live
            };
            let result = send(provider, request, &mut |signal| {
                if first.is_none() && !signal.assistant_text.trim().is_empty() {
                    first = Some(signal.assistant_text);
                }
            });
            let basic = match result {
                Ok(events) if extended => {
                    let basic = observe_exchange(&attempt, &events, first.as_deref())?;
                    let thinking = thinking_check(config, &basic, &events);
                    sample = Some((events, thinking));
                    basic
                }
                other => observe_dispatch(&attempt, other, first.as_deref())?,
            };
            if basic.completed_assistant {
                provider
                    .set_tool_directory(config.provider_probe_tools())
                    .expect("all built-in adapters accept the task plan directory");
            }
            Some(basic)
        },
        // The bad-key port has a separate broker. Check the original credential
        // and egress grant before handing off the last request.
        |provider| provider.check_successor_request_ready().is_ok(),
    );
    if let Some((events, thinking)) = sample {
        report.record(thinking);
        extended_checks(
            config.provider_target(),
            &mut provider,
            &events,
            &mut report,
        );
    }
    Ok(report)
}

fn thinking_check(
    config: &ProductConfig,
    basic: &ExchangeObservation,
    events: &[ProviderEvent],
) -> ProviderProbeCheck {
    const CHECK: &str = "thinking_configuration";
    let enabled = config
        .reasoning_effort()
        .is_some_and(|effort| !matches!(effort.as_str(), "none" | "off"))
        || config.anthropic_thinking().is_some()
        || config
            .gemini_thinking()
            .is_some_and(|setting| setting.budget_tokens() != Some(0));
    if !enabled {
        return not_run(CHECK);
    }
    exchange_check(CHECK, Some(basic), |response| {
        response.completed_assistant
            && reasoning_observed(config.provider_target().api_surface().name(), events)
    })
}

fn reasoning_observed(surface: &str, events: &[ProviderEvent]) -> bool {
    events.iter().any(|event| match event {
        ProviderEvent::PublicReasoningDelta { fragment, .. } => !fragment.trim().is_empty(),
        ProviderEvent::AssistantContinuation { continuation, .. } => {
            native::has_thinking(surface, continuation)
        }
        ProviderEvent::UsageObserved { usage, .. } => {
            usage.source() == UsageSource::ProviderReported
                && usage.finality() == UsageFinality::Final
                && usage.reasoning_tokens().is_some_and(|tokens| tokens > 0)
        }
        _ => false,
    })
}

fn extended_checks(
    target: &ProviderTargetV1,
    provider: &mut HttpProviderPort,
    events: &[ProviderEvent],
    report: &mut ProviderProbeReport,
) {
    let basic = text_request("provider-probe-basic");
    // A long Gemini decode can offer a checkpoint before the basic reply is complete.
    let checkpoint = target.provider_kind().as_str() == "gemini"
        && events
            .iter()
            .any(|event| matches!(event, ProviderEvent::ContinuationOffered { .. }))
        && !report
            .checks
            .iter()
            .any(|check| check.failure_class.is_some());
    if (!report.passed() && !checkpoint)
        || provider.check_successor_request_ready().is_err()
        || provider.set_tool_directory(Vec::new()).is_err()
    {
        return;
    }
    let native = native::probe(target, provider, &basic, events);
    let proceed = matches!(
        native.status,
        ProviderProbeCheckStatus::Passed | ProviderProbeCheckStatus::NotRun
    );
    report.record(native);
    if !report.passed() || !proceed || provider.check_successor_request_ready().is_err() {
        return;
    }
    if target.api_surface().name() == "chat_completions"
        || crate::product::workspace_image_target_supported(target)
    {
        let image = dispatch(provider, image::request());
        report.record(exchange_check("image_input", image.as_ref(), |response| {
            response.image_matched
        }));
        // An incorrect answer still completed. Do not follow a provider error
        // (including a rate or balance limit) with another request.
        if !image.is_some_and(|response| response.completed_assistant) {
            return;
        }
    }
    if provider.check_successor_request_ready().is_ok() {
        report.record(cancellation_check(provider));
    }
}

fn cancellation_check(provider: &mut HttpProviderPort) -> ProviderProbeCheck {
    let attempt = ModelAttemptId::new("provider-probe-cancel-attempt").unwrap();
    let request = start_request(
        attempt.clone(),
        TurnId::new("provider-probe-cancel-turn").unwrap(),
        "Write the numbers one to sixty-four in English, one per line.".to_owned(),
    );
    let result = provider.send_cancellation_probe(request);
    let cancelled = result.as_ref().is_ok_and(|(attempted, _)| *attempted);
    let result = result.map(|(_, events)| events);
    let stopped = result.as_ref().is_ok_and(|events| {
        let Some(ProviderEvent::Terminal { terminal, .. }) = events.last() else {
            return false;
        };
        matches!(
            terminal.cause(),
            Some(
                ProviderTerminalCause::LocalTransportAbort
                    | ProviderTerminalCause::ProviderConfirmedCancellation
            )
        )
    });
    let observation = observe_dispatch(&attempt, result, None);
    let mut check = exchange_check("cancellation", observation.as_ref(), |response| {
        stopped
            && matches!(
                response.terminal,
                Some(
                    ProviderProbeTerminalOutcome::OutcomeUnknown
                        | ProviderProbeTerminalOutcome::Cancelled
                )
            )
    });
    // No text means that cancellation itself was never attempted. Keep
    // the original request's terminal and diagnostics for the operator.
    if !cancelled {
        check.status = ProviderProbeCheckStatus::NotRun;
    }
    check
}

pub fn run_provider_probe(
    target: &ProviderTargetV1,
    provider: &mut dyn ProviderPort,
    error_provider: &mut dyn ProviderPort,
    evidence_class: ProviderProbeEvidenceClass,
    observed_at_unix_ms: u64,
) -> ProviderProbeReport {
    run_probe(
        target,
        provider,
        error_provider,
        evidence_class,
        observed_at_unix_ms,
        dispatch,
        |_| true,
    )
}

fn run_probe<P: ProviderPort + ?Sized>(
    target: &ProviderTargetV1,
    provider: &mut P,
    error_provider: &mut dyn ProviderPort,
    evidence_class: ProviderProbeEvidenceClass,
    observed_at_unix_ms: u64,
    send_basic: impl FnOnce(&mut P, ProviderRequest) -> Option<ExchangeObservation>,
    error_request_ready: impl FnOnce(&mut P) -> bool,
) -> ProviderProbeReport {
    let Ok(policy) = validate_provider_endpoint(target) else {
        return blocked_report(target, observed_at_unix_ms);
    };
    if evidence_class == ProviderProbeEvidenceClass::NotRun {
        return blocked_report(target, observed_at_unix_ms);
    }
    let Some(basic) = send_basic(provider, text_request("provider-probe-basic")) else {
        return blocked_report(target, observed_at_unix_ms);
    };

    let mut tool = None;
    let mut continuation = None;
    if basic.completed_assistant {
        let attempt = ModelAttemptId::new("provider-probe-tool-attempt")
            .expect("fixed Provider probe attempt ID is valid");
        let turn =
            TurnId::new("provider-probe-tool-turn").expect("fixed Provider probe Turn ID is valid");
        let prompt = task_plan_prompt();
        tool = dispatch(
            provider,
            start_request(attempt.clone(), turn.clone(), prompt.clone()),
        );
        if let Some(proposal) = tool
            .as_ref()
            .and_then(|observation| observation.task_plan.clone())
            && let Some(request) = continuation_request(turn, attempt, prompt, proposal)
        {
            continuation = dispatch(provider, request);
        }
    }

    let primary = std::iter::once(&basic)
        .chain(tool.iter())
        .chain(continuation.iter());
    let usage_observed = primary
        .clone()
        .any(|observation| observation.provider_final_usage_observed);
    let usage_status = if usage_observed {
        ProviderProbeCheckStatus::Passed
    } else if primary
        .clone()
        .any(|observation| observation.terminal == Some(ProviderProbeTerminalOutcome::Completed))
    {
        ProviderProbeCheckStatus::Failed
    } else {
        ProviderProbeCheckStatus::NotRun
    };

    let inject_error = policy == ProviderEndpointPolicy::Https;
    let error = if inject_error
        && continuation
            .as_ref()
            .is_some_and(|observation| observation.completed_assistant)
        && error_request_ready(provider)
    {
        dispatch(error_provider, text_request("provider-probe-error"))
    } else {
        None
    };
    let classified = primary
        .clone()
        .find(|observation| observation.service_failure)
        .or(error.as_ref());
    let terminal_valid = primary
        .chain(error.iter())
        .all(|observation| observation.terminal.is_some());
    let mut checks = vec![
        exchange_check(BASIC_CHECK, Some(&basic), |observation| {
            observation.completed_assistant
        }),
        exchange_check(TOOL_CHECK, tool.as_ref(), |observation| {
            observation.task_plan.is_some()
        }),
        exchange_check(CONTINUATION_CHECK, continuation.as_ref(), |observation| {
            observation.completed_assistant
        }),
        ProviderProbeCheck {
            status: usage_status,
            provider_final_usage_observed: usage_observed,
            ..not_run(USAGE_CHECK)
        },
        ProviderProbeCheck {
            status: if terminal_valid {
                ProviderProbeCheckStatus::Passed
            } else {
                ProviderProbeCheckStatus::Failed
            },
            ..not_run(TERMINAL_CHECK)
        },
        exchange_check(ERROR_CHECK, classified, |observation| {
            observation.service_failure
                && (error.is_none()
                    || observation.failure_class == Some(ProviderProbeFailureClass::Authentication))
        }),
    ];

    let passed = checks
        .iter()
        .filter(|check| inject_error || check.name != ERROR_CHECK)
        .all(|check| check.status == ProviderProbeCheckStatus::Passed);
    checks.extend(OPTIONAL_CHECKS.map(|name| {
        if name == "streaming_text" && basic.streamed {
            exchange_check(name, Some(&basic), |_| true)
        } else {
            not_run(name)
        }
    }));

    ProviderProbeReport {
        schema_version: PROVIDER_PROBE_SCHEMA_VERSION,
        observed_at_unix_ms,
        evidence_class,
        verification: if passed {
            ProviderProbeVerification::Passed
        } else {
            ProviderProbeVerification::Failed
        },
        target: ProviderProbeTarget::from(target),
        checks,
    }
}

fn text_request(prefix: &str) -> ProviderRequest {
    start_request(
        ModelAttemptId::new(format!("{prefix}-attempt"))
            .expect("fixed Provider probe attempt ID is valid"),
        TurnId::new(format!("{prefix}-turn")).expect("fixed Provider probe Turn ID is valid"),
        BASIC_PROMPT.to_owned(),
    )
}

fn unix_milliseconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock must not precede the Unix epoch")
        .as_millis()
        .try_into()
        .expect("system clock must fit the Provider probe timestamp")
}

fn not_run(name: &'static str) -> ProviderProbeCheck {
    ProviderProbeCheck {
        name,
        status: ProviderProbeCheckStatus::NotRun,
        terminal: None,
        failure_class: None,
        provider_final_usage_observed: false,
    }
}

fn exchange_check(
    name: &'static str,
    observation: Option<&ExchangeObservation>,
    passed: impl FnOnce(&ExchangeObservation) -> bool,
) -> ProviderProbeCheck {
    let Some(observation) = observation else {
        return not_run(name);
    };
    ProviderProbeCheck {
        name,
        status: if passed(observation) {
            ProviderProbeCheckStatus::Passed
        } else if name != ERROR_CHECK
            && observation.service_failure
            && observation.failure_class == Some(ProviderProbeFailureClass::UnsupportedCapability)
        {
            ProviderProbeCheckStatus::Unsupported
        } else {
            ProviderProbeCheckStatus::Failed
        },
        terminal: observation.terminal,
        failure_class: observation.failure_class,
        provider_final_usage_observed: observation.provider_final_usage_observed,
    }
}

#[derive(Clone)]
struct AcceptedTaskPlan {
    proposal: codepursuit_core::ToolProposal,
    result: ToolResult,
}

#[derive(Default)]
struct ExchangeObservation {
    terminal: Option<ProviderProbeTerminalOutcome>,
    failure_class: Option<ProviderProbeFailureClass>,
    service_failure: bool,
    provider_final_usage_observed: bool,
    completed_assistant: bool,
    streamed: bool,
    image_matched: bool,
    task_plan: Option<AcceptedTaskPlan>,
}

fn dispatch(
    provider: &mut (impl ProviderPort + ?Sized),
    request: ProviderRequest,
) -> Option<ExchangeObservation> {
    let attempt_id = request.attempt_id().clone();
    observe_dispatch(&attempt_id, provider.send(request), None)
}

fn observe_dispatch(
    attempt_id: &ModelAttemptId,
    result: Result<Vec<ProviderEvent>, RuntimePortError>,
    preview: Option<&str>,
) -> Option<ExchangeObservation> {
    match result {
        Ok(events) => observe_exchange(attempt_id, &events, preview),
        Err(error) if error.kind() == &RuntimePortErrorKind::ProviderDispatchNotStarted => None,
        Err(error) => Some(ExchangeObservation {
            failure_class: Some(match error.kind() {
                RuntimePortErrorKind::ProviderDispatchOutcomeUnknown => {
                    ProviderProbeFailureClass::Transport
                }
                _ => ProviderProbeFailureClass::ProviderError,
            }),
            ..ExchangeObservation::default()
        }),
    }
}

fn observe_exchange(
    attempt_id: &ModelAttemptId,
    events: &[ProviderEvent],
    preview: Option<&str>,
) -> Option<ExchangeObservation> {
    let [body @ .., ProviderEvent::Terminal { terminal, .. }] = events else {
        return Some(ExchangeObservation::default());
    };
    if events.iter().any(|event| event.attempt_id() != attempt_id)
        || body
            .iter()
            .any(|event| matches!(event, ProviderEvent::Terminal { .. }))
        || body
            .iter()
            .filter(|event| matches!(event, ProviderEvent::TransportEnded { .. }))
            .count()
            != 1
    {
        return Some(ExchangeObservation::default());
    }
    let failure = match terminal.cause() {
        Some(ProviderTerminalCause::NotDispatched) => return None,
        Some(ProviderTerminalCause::Failure(error)) => Some(error),
        _ => None,
    };
    let rejected = body.iter().any(|event| {
        matches!(event,
            ProviderEvent::DiagnosticObserved { diagnostic, .. }
                if diagnostic.disposition() == ProviderDiagnosticDisposition::RejectedUnsafe
        )
    });
    // A rejected protocol frame or model mismatch is a local adapter decision.
    let service_failure = !rejected
        && failure.is_some_and(|error| {
            error.class() != ProviderFailureClass::UnsupportedCapability
                || error.code() == "unsupported_capability"
        });
    let provider_final_usage_observed = body.iter().any(|event| {
        matches!(
            event,
            ProviderEvent::UsageObserved { usage, .. }
                if usage.source() == UsageSource::ProviderReported
                    && usage.finality() == UsageFinality::Final
        )
    });
    let mut observation = ExchangeObservation {
        terminal: Some(terminal.outcome().into()),
        failure_class: failure.map(|error| error.class().into()),
        service_failure,
        provider_final_usage_observed,
        ..ExchangeObservation::default()
    };
    if terminal.outcome() == ModelAttemptOutcome::Completed {
        // Keep the remote terminal and usage even if the runtime rejects the output.
        let Ok((items, calls)) =
            codepursuit_core::RuntimeDriver::default().accepted_provider_output(attempt_id, events)
        else {
            return Some(observation);
        };
        if let ([item], []) = (items.as_slice(), calls.as_slice()) {
            let text = item.text();
            observation.completed_assistant = !text.trim().is_empty();
            observation.image_matched = image::matches(text);
            observation.streamed = preview.is_some_and(|prefix| {
                !prefix.trim().is_empty()
                    && text
                        .strip_prefix(prefix)
                        .is_some_and(|tail| !tail.trim().is_empty())
            });
        }
        if let [tool] = calls.as_slice() {
            observation.task_plan = accepted_task_plan(tool);
        }
    }
    Some(observation)
}

fn accepted_task_plan(tool: &codepursuit_core::FinalizedToolCall) -> Option<AcceptedTaskPlan> {
    let arguments = tool.arguments();
    if tool.name() != TASK_PLAN_OPERATION || !valid_task_plan(arguments) {
        return None;
    }
    let proposal = codepursuit_core::ToolProposal::new(
        tool.tool_call_id().clone(),
        TASK_PLAN_OPERATION,
        arguments.to_owned(),
    )
    .ok()?;
    let result = ToolResult::json(
        arguments.to_owned(),
        ToolResultSensitivity::Workspace,
        ToolResultInjectionBoundary::ToolOutput,
    )
    .ok()?;
    Some(AcceptedTaskPlan { proposal, result })
}

fn valid_task_plan(arguments: &str) -> bool {
    // A typed parse rejects duplicate keys before we synthesize an Applied result.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ProbePlan {
        #[serde(default = "default_schema")]
        schema_version: u16,
        explanation: Option<()>,
        steps: [crate::TaskPlanStepView; 1],
    }

    fn default_schema() -> u16 {
        BUILTIN_TOOL_SCHEMA_VERSION
    }

    let Ok(plan) = serde_json::from_str::<ProbePlan>(arguments) else {
        return false;
    };
    // Serde also accepts positional arrays for structs. The tool requires objects.
    let Ok(Value::Object(object)) = serde_json::from_str(arguments) else {
        return false;
    };
    plan.schema_version == BUILTIN_TOOL_SCHEMA_VERSION
        && plan.explanation.is_none()
        && object
            .get("steps")
            .and_then(|steps| steps.get(0))
            .is_some_and(Value::is_object)
        && plan.steps[0].description == TOOL_STEP_DESCRIPTION
        && plan.steps[0].status == crate::TaskPlanStepStatusView::Completed
}

fn start_request(attempt_id: ModelAttemptId, turn_id: TurnId, input: String) -> ProviderRequest {
    ProviderRequest::Start {
        attempt_id,
        context: ContextCompiler::default()
            .compile(
                ContextEpoch(1),
                &[SemanticLedgerEntry::UserInputAccepted {
                    turn_id,
                    source: TurnInputSource::User,
                    input,
                    attachments: Vec::new(),
                }],
            )
            .expect("fixed Provider probe input fits the canonical context"),
    }
}

fn task_plan_prompt() -> String {
    format!(
        "Call the only available tool exactly once with this JSON object, then stop: {{\"explanation\":null,\"steps\":[{{\"description\":\"{TOOL_STEP_DESCRIPTION}\",\"status\":\"completed\"}}]}}"
    )
}

fn continuation_request(
    turn_id: TurnId,
    attempt_id: ModelAttemptId,
    input: String,
    proposal: AcceptedTaskPlan,
) -> Option<ProviderRequest> {
    let AcceptedTaskPlan { proposal, result } = proposal;
    let tool_call_id = proposal.tool_call_id().clone();
    let effect_id = EffectId::new(format!("builtin-effect:{}", tool_call_id.as_str())).ok()?;
    let principal = ToolPrincipal::new(
        ToolPrincipalKind::Builtin,
        BUILTIN_TOOL_PRINCIPAL_ID_V1,
        WorkspaceId::new("provider-probe").expect("fixed Provider probe Workspace ID is valid"),
    )
    .expect("fixed Provider probe Tool principal is valid");
    let intent = ToolIntent::new(
        tool_call_id.clone(),
        principal,
        TASK_PLAN_OPERATION,
        proposal.finalized_arguments().to_owned(),
        Vec::new(),
        Vec::new(),
        vec![PlannedEffect::new(
            effect_id.clone(),
            EffectRecovery::SafeRetry,
        )],
    )
    .expect("an accepted Provider probe task plan fits a canonical ToolIntent");
    let outcome = CanonicalToolOutcome::Effect(EffectToolOutcome {
        effect_id,
        outcome: EffectOutcome::Applied,
        result: Some(result),
    });
    let intent_digest = intent.digest().clone();
    let ledger = vec![
        SemanticLedgerEntry::UserInputAccepted {
            turn_id: turn_id.clone(),
            source: TurnInputSource::User,
            input,
            attachments: Vec::new(),
        },
        SemanticLedgerEntry::CanonicalToolIntentRecorded {
            turn_id: turn_id.clone(),
            attempt_id: attempt_id.clone(),
            tool_call_id: tool_call_id.clone(),
            proposal,
            intent,
        },
        SemanticLedgerEntry::CanonicalToolOutcomeCommitted {
            turn_id,
            attempt_id,
            tool_call_id,
            intent_digest,
            outcome,
        },
    ];
    let attempt_id = ModelAttemptId::new("provider-probe-continuation-attempt")
        .expect("fixed Provider probe continuation Attempt ID is valid");
    let Ok(context) = ContextCompiler::default().compile(ContextEpoch(1), &ledger) else {
        return None;
    };
    Some(ProviderRequest::Continue {
        attempt_id,
        context,
    })
}

#[cfg(test)]
mod tests {
    use super::{ModelAttemptId, ProviderEvent};
    use codepursuit_protocol::AssistantItemId;

    #[test]
    fn thinking_requires_observed_reasoning_or_positive_final_provider_tokens() {
        use codepursuit_core::{ProviderUsage, UsageFinality, UsageSource};
        let attempt = ModelAttemptId::new("probe").unwrap();
        for (source, finality, tokens, expected) in [
            (
                UsageSource::LocalEstimate,
                UsageFinality::Provisional,
                Some(3),
                false,
            ),
            (
                UsageSource::ProviderReported,
                UsageFinality::Provisional,
                Some(3),
                false,
            ),
            (
                UsageSource::ProviderReported,
                UsageFinality::Final,
                None,
                false,
            ),
            (
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(0),
                false,
            ),
            (
                UsageSource::ProviderReported,
                UsageFinality::Final,
                Some(3),
                true,
            ),
        ] {
            let event = ProviderEvent::UsageObserved {
                attempt_id: attempt.clone(),
                usage: ProviderUsage::new(
                    source,
                    finality,
                    Some(1),
                    Some(4),
                    None,
                    tokens,
                    Some(5),
                )
                .unwrap(),
            };
            assert_eq!(super::reasoning_observed("responses", &[event]), expected);
        }
        for (text, expected) in [(" ", false), ("summary", true)] {
            let event = ProviderEvent::PublicReasoningDelta {
                attempt_id: attempt.clone(),
                assistant_item_id: AssistantItemId::new("message").unwrap(),
                fragment: text.to_owned(),
            };
            assert_eq!(super::reasoning_observed("responses", &[event]), expected);
        }
    }

    #[test]
    fn probe_counts_commentary_as_one_finalized_assistant_item() {
        let attempt_id = ModelAttemptId::new("probe-attempt").unwrap();
        let item = AssistantItemId::new("probe-message").unwrap();
        let mut events = vec![
            ProviderEvent::AssistantItemStarted {
                attempt_id: attempt_id.clone(),
                assistant_item_id: item.clone(),
            },
            ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id: item.clone(),
                fragment: "Ready.".to_owned(),
            },
            ProviderEvent::AssistantCommentaryFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: item.clone(),
            },
            ProviderEvent::AssistantProposalAccepted {
                attempt_id: attempt_id.clone(),
                assistant_item_ids: vec![item.clone()],
                tool_call_ids: Vec::new(),
            },
        ];
        events.push(ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        });
        events.push(ProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal: codepursuit_core::ProviderTerminal::completed(),
        });
        for (preview, expected) in [
            (Some("Rea"), true),
            (Some("Ready."), false),
            (Some("Other"), false),
            (None, false),
        ] {
            let observation = super::observe_exchange(&attempt_id, &events, preview).unwrap();
            assert!(observation.completed_assistant);
            assert_eq!(observation.streamed, expected, "{preview:?}");
        }

        let mut oversized = events.clone();
        oversized.insert(
            2,
            ProviderEvent::AssistantContinuation {
                attempt_id: attempt_id.clone(),
                assistant_item_id: item.clone(),
                continuation: codepursuit_core::AssistantContinuation::new(
                    "x".repeat(codepursuit_core::MAX_RESPONSE_REPLAY_BYTES),
                ),
            },
        );
        let rejected = super::observe_exchange(&attempt_id, &oversized, Some("Rea")).unwrap();
        assert!(!rejected.completed_assistant);
        assert!(!rejected.streamed);
        assert_eq!(
            rejected.terminal,
            Some(super::ProviderProbeTerminalOutcome::Completed)
        );

        events.insert(
            3,
            ProviderEvent::AssistantItemFinalized {
                attempt_id: attempt_id.clone(),
                assistant_item_id: item,
            },
        );
        let observation = super::observe_exchange(&attempt_id, &events, Some("Rea")).unwrap();
        assert!(!observation.completed_assistant);
        assert!(!observation.streamed);
    }
}
