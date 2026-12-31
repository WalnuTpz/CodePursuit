use crate::request::{
    EncodedProviderRequest, ProviderToolDefinition, sealed::NativeProviderRequestEncoder,
};
use codepursuit_core::{
    AssistantContinuation, ContextBudgetConsumer, ContextBudgetError, ModelContextLimits,
    ProviderDiagnostic, ProviderDiagnosticDisposition, ProviderEvent, ProviderFailureClass,
    ProviderModelIdentity, ProviderRequest, ProviderRequestModels, ProviderServiceTier,
    ProviderSpeed, ProviderTargetV1, ProviderTerminal, ProviderUsage, SafeProviderError,
};
use codepursuit_protocol::{AssistantItemId, ModelAttemptId};
use serde_json::Value;
use std::error::Error;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A single user-selected native reasoning token.
///
/// The token is deliberately provider-agnostic at this boundary.  The
/// adapter for the selected API surface decides whether it can encode it;
/// keeping the value bounded here prevents arbitrary request options from
/// entering the provider chain while still allowing a newly documented token
/// to be tried without a client release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeReasoningEffort(String);

impl NativeReasoningEffort {
    pub fn new(value: impl Into<String>) -> Result<Self, ProviderAdapterError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(ProviderAdapterError::new(
                "native reasoning effort must be a non-empty ASCII token of at most 64 bytes",
            ));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Levels with direct DeepSeek Chat documentation for known exact IDs.
    /// An empty slice means the directory has not supplied a menu for the
    /// target; it does not mean an explicit user token is rejected.
    pub fn known_levels_for(target: &ProviderTargetV1) -> &'static [&'static str] {
        if target.provider_kind().as_str() == "deepseek"
            && matches!(
                (target.api_surface().name(), target.model().as_str()),
                (
                    "chat_completions",
                    "deepseek-flash" | "deepseek-v4-flash" | "deepseek-v4-pro"
                ) | ("responses", "deepseek-flash")
            )
        {
            &["none", "low", "high", "max"]
        } else {
            &[]
        }
    }

    pub fn is_supported_surface(target: &ProviderTargetV1) -> bool {
        matches!(
            (target.provider_kind().as_str(), target.api_surface().name()),
            ("openai", "responses")
                | ("deepseek", "chat_completions")
                | ("deepseek", "responses")
                | ("anthropic", "messages")
                | ("kimi", "chat_completions")
                | ("zai", "chat_completions")
        )
    }
}

impl fmt::Display for NativeReasoningEffort {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl std::str::FromStr for NativeReasoningEffort {
    type Err = ProviderAdapterError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

// SSE repeats response metadata for each token; this bounds wire bytes, not source size.
pub(crate) const MAX_NATIVE_EXCHANGE_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_NATIVE_REQUEST_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeTransportEnd {
    CleanEof,
    Pending,
    LocalAbort,
    IoError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderAdapterError {
    detail: &'static str,
}

impl ProviderAdapterError {
    pub(crate) fn new(detail: &'static str) -> Self {
        Self { detail }
    }

    pub fn detail(&self) -> &'static str {
        self.detail
    }
}

impl fmt::Display for ProviderAdapterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.detail)
    }
}

impl Error for ProviderAdapterError {}

pub trait NativeProviderAdapter: NativeProviderRequestEncoder {
    fn set_service_tier(
        &mut self,
        service_tier: Option<ProviderServiceTier>,
    ) -> Result<(), ProviderAdapterError> {
        if service_tier.is_some() {
            return Err(ProviderAdapterError::new(
                "service tier is not available on this Provider surface",
            ));
        }
        Ok(())
    }

    fn set_anthropic_speed(
        &mut self,
        speed: Option<ProviderSpeed>,
    ) -> Result<(), ProviderAdapterError> {
        if speed.is_some() {
            return Err(ProviderAdapterError::new(
                "Anthropic speed is not available on this Provider surface",
            ));
        }
        Ok(())
    }

    fn set_tool_directory(
        &mut self,
        _tools: Vec<ProviderToolDefinition>,
    ) -> Result<(), ProviderAdapterError> {
        Err(ProviderAdapterError::new(
            "Provider adapter does not support changing its Tool directory",
        ))
    }

    fn context_budget_consumer(
        &self,
        max_output_tokens: Option<std::num::NonZeroU32>,
        limits: Option<ModelContextLimits>,
    ) -> Result<std::sync::Arc<dyn ContextBudgetConsumer>, ContextBudgetError> {
        let _ = (max_output_tokens, limits);
        Err(ContextBudgetError::InvalidConfiguration(
            "Provider adapter does not expose a context budget encoder".to_owned(),
        ))
    }

    /// Build a stateful preview parser for one response attempt.
    ///
    /// The transport passes the accumulated chunk slice for compatibility with
    /// the canonical normalizer. A live parser must consume only chunks it has
    /// not seen before; it must never normalize the accumulated response again.
    fn live_preview(
        &self,
        _attempt_id: &ModelAttemptId,
    ) -> Option<Box<dyn NativeProviderLivePreview>> {
        None
    }

    /// Build a preview parser with the current ProviderRequest available.
    /// Adapters that map history-only wire names may override this.
    fn live_preview_for_request(
        &self,
        request: &ProviderRequest,
        attempt_id: &ModelAttemptId,
    ) -> Option<Box<dyn NativeProviderLivePreview>> {
        let _ = request;
        self.live_preview(attempt_id)
    }

    /// Opt-in preview must not alter subsequent canonical normalization or final semantics.
    fn normalize_live_preview(
        &self,
        _attempt_id: &ModelAttemptId,
        _chunks: &[Vec<u8>],
    ) -> Option<Vec<ProviderEvent>> {
        None
    }

    fn normalize(
        &self,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
    ) -> Vec<ProviderEvent>;

    /// Normalize a response with access to its original ProviderRequest.
    /// Adapters that map history-only wire names may override this; unknown names
    /// should remain unknown.
    fn normalize_for_request(
        &self,
        request: &ProviderRequest,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
    ) -> Vec<ProviderEvent> {
        let _ = request;
        self.normalize(attempt_id, chunks, transport_end)
    }

    /// Normalize the exchange using the request that was actually encoded for dispatch.
    fn normalize_for_encoded_request(
        &self,
        request: &ProviderRequest,
        encoded: &EncodedProviderRequest,
        target: &ProviderTargetV1,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
    ) -> Vec<ProviderEvent> {
        let _ = (encoded, target);
        self.normalize_for_request(request, attempt_id, chunks, transport_end)
    }
}

pub trait NativeProviderLivePreview {
    /// Decode and normalize only newly appended chunks from `chunks`.
    fn push(&mut self, chunks: &[Vec<u8>]) -> Option<Vec<ProviderEvent>>;
}

fn joined_bytes(chunks: &[Vec<u8>]) -> Result<Vec<u8>, ProviderAdapterError> {
    let size = chunks
        .iter()
        .try_fold(0usize, |total, chunk| total.checked_add(chunk.len()))
        .ok_or_else(|| ProviderAdapterError::new("native Provider exchange size overflow"))?;
    if size > MAX_NATIVE_EXCHANGE_BYTES {
        return Err(ProviderAdapterError::new(
            "native Provider exchange exceeds its byte limit",
        ));
    }
    let mut bytes = Vec::with_capacity(size);
    for chunk in chunks {
        bytes.extend_from_slice(chunk);
    }
    Ok(bytes)
}

fn decoded_body(
    chunks: &[Vec<u8>],
    transport_end: NativeTransportEnd,
) -> Result<(String, bool, Option<ProviderAdapterError>), ProviderAdapterError> {
    match String::from_utf8(joined_bytes(chunks)?) {
        Ok(body) => Ok((body, false, None)),
        Err(error) => {
            let valid_up_to = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(valid_up_to);
            let prefix =
                String::from_utf8(bytes).expect("valid_up_to identifies a valid UTF-8 prefix");
            let decode_error = (transport_end == NativeTransportEnd::CleanEof)
                .then(|| ProviderAdapterError::new("native Provider exchange is not valid UTF-8"));
            Ok((prefix, true, decode_error))
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NativeSseFrame {
    pub(crate) event: Option<String>,
    pub(crate) value: Value,
}

/// Incremental SSE framing shared by native Provider preview parsers.
///
/// This only handles transport framing and JSON decoding. Surface-specific
/// lifecycle validation remains in each adapter's existing normalizer state.
#[derive(Debug, Default)]
pub(crate) struct NativeSseDecoder {
    line: Vec<u8>,
    skip_lf: bool,
    first_line: bool,
    event: Option<String>,
    data_lines: Vec<String>,
}

impl NativeSseDecoder {
    pub(crate) fn new() -> Self {
        Self {
            first_line: true,
            ..Self::default()
        }
    }

    pub(crate) fn push(
        &mut self,
        bytes: &[u8],
    ) -> Result<Vec<NativeSseFrame>, ProviderAdapterError> {
        let mut frames = Vec::new();
        for byte in bytes {
            if self.skip_lf {
                self.skip_lf = false;
                if *byte == b'\n' {
                    continue;
                }
            }
            match byte {
                b'\r' => {
                    self.dispatch_line(&mut frames)?;
                    self.skip_lf = true;
                }
                b'\n' => self.dispatch_line(&mut frames)?,
                byte => self.line.push(*byte),
            }
        }
        Ok(frames)
    }

    fn dispatch_line(
        &mut self,
        frames: &mut Vec<NativeSseFrame>,
    ) -> Result<(), ProviderAdapterError> {
        let mut line = std::mem::take(&mut self.line);
        if self.first_line {
            self.first_line = false;
            if line.starts_with(&[0xef, 0xbb, 0xbf]) {
                line.drain(..3);
            }
        }
        let line = std::str::from_utf8(&line)
            .map_err(|_| ProviderAdapterError::new("native Provider SSE line is not UTF-8"))?;
        if line.is_empty() {
            self.dispatch_frame(frames)?;
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = line.split_once(':').map_or((line, ""), |(field, value)| {
            (field, value.strip_prefix(' ').unwrap_or(value))
        });
        match field {
            "data" => self.data_lines.push(value.to_owned()),
            "event" => self.event = Some(value.to_owned()),
            "id" | "retry" => {}
            _ => {}
        }
        Ok(())
    }

    fn dispatch_frame(
        &mut self,
        frames: &mut Vec<NativeSseFrame>,
    ) -> Result<(), ProviderAdapterError> {
        if let Some(frame) = take_sse_frame(&mut self.event, &mut self.data_lines)? {
            frames.push(frame);
        }
        Ok(())
    }
}

fn take_sse_frame(
    event: &mut Option<String>,
    data_lines: &mut Vec<String>,
) -> Result<Option<NativeSseFrame>, ProviderAdapterError> {
    if data_lines.is_empty() {
        *event = None;
        return Ok(None);
    }
    let payload = data_lines.join("\n");
    data_lines.clear();
    let event = event.take().filter(|value| !value.is_empty());
    if payload.trim() == "[DONE]" {
        return Ok(Some(NativeSseFrame {
            event,
            value: Value::String("[DONE]".to_owned()),
        }));
    }
    let value = serde_json::from_str(&payload).map_err(|_| {
        ProviderAdapterError::new("native Provider SSE frame contains malformed JSON")
    })?;
    Ok(Some(NativeSseFrame { event, value }))
}

fn dispatch_sse_frame(
    event: &mut Option<String>,
    data_lines: &mut Vec<String>,
    frames: &mut Vec<NativeSseFrame>,
    transport_end: NativeTransportEnd,
    malformed_tail: &mut bool,
) -> Result<bool, ProviderAdapterError> {
    match take_sse_frame(event, data_lines) {
        Ok(Some(frame)) => {
            frames.push(frame);
            Ok(true)
        }
        Ok(None) => Ok(true),
        Err(_) if transport_end != NativeTransportEnd::CleanEof => {
            *malformed_tail = true;
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn parse_sse_frames(
    chunks: &[Vec<u8>],
    transport_end: NativeTransportEnd,
) -> Result<(Vec<NativeSseFrame>, bool), ProviderAdapterError> {
    let (frames, malformed_tail, error) = parse_sse_frames_with_prefix(chunks, transport_end)?;
    if let Some(error) = error {
        return Err(error);
    }
    Ok((frames, malformed_tail))
}

pub(crate) fn parse_sse_frames_with_prefix(
    chunks: &[Vec<u8>],
    transport_end: NativeTransportEnd,
) -> Result<(Vec<NativeSseFrame>, bool, Option<ProviderAdapterError>), ProviderAdapterError> {
    let (body, malformed_utf8_tail, decode_error) = decoded_body(chunks, transport_end)?;
    let body = body.strip_prefix('\u{feff}').unwrap_or(&body);
    let mut frames = Vec::new();
    let mut malformed_tail = malformed_utf8_tail;
    let mut frame_event = None;
    let mut data_lines = Vec::new();

    let bytes = body.as_bytes();
    let mut line_start = 0;
    let mut cursor = 0;
    while cursor < bytes.len() {
        if !matches!(bytes[cursor], b'\r' | b'\n') {
            cursor += 1;
            continue;
        }

        let line = &body[line_start..cursor];
        if line.is_empty() {
            match dispatch_sse_frame(
                &mut frame_event,
                &mut data_lines,
                &mut frames,
                transport_end,
                &mut malformed_tail,
            ) {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => return Ok((frames, true, decode_error.or(Some(error)))),
            }
        } else {
            if !line.starts_with(':') {
                let (field, value) = line.split_once(':').map_or((line, ""), |(field, value)| {
                    (field, value.strip_prefix(' ').unwrap_or(value))
                });
                match field {
                    "data" => data_lines.push(value.to_owned()),
                    "event" => frame_event = Some(value.to_owned()),
                    "id" | "retry" => {}
                    _ => {
                        // Unknown SSE transport fields are ignored by the SSE specification.
                        // Native semantic discriminators remain inside the JSON payload and are
                        // checked by the surface adapter.
                    }
                }
            }
        }

        cursor += 1;
        if bytes[cursor - 1] == b'\r' && bytes.get(cursor) == Some(&b'\n') {
            cursor += 1;
        }
        line_start = cursor;
    }

    if line_start < body.len() {
        let line = &body[line_start..];
        if !line.starts_with(':') {
            let (field, value) = line.split_once(':').map_or((line, ""), |(field, value)| {
                (field, value.strip_prefix(' ').unwrap_or(value))
            });
            match field {
                "data" => data_lines.push(value.to_owned()),
                "event" | "id" | "retry" => {}
                _ => {}
            }
        }
    }

    if !data_lines.is_empty() {
        // An SSE event with data is dispatched only by an empty-line delimiter. Comments and
        // field-only frames carry no native semantic payload and are ignored at EOF.
        malformed_tail = true;
    }
    Ok((frames, malformed_tail, decode_error))
}

pub(crate) fn assistant_continuation_event(
    target: &ProviderTargetV1,
    attempt_id: &ModelAttemptId,
    assistant_item_id: &AssistantItemId,
    continuation: AssistantContinuation,
) -> ProviderEvent {
    ProviderEvent::AssistantContinuation {
        attempt_id: attempt_id.clone(),
        assistant_item_id: assistant_item_id.clone(),
        continuation: continuation.with_origin(target.connection_digest(), target.model().clone()),
    }
}

pub(crate) fn protocol_failure_events(
    attempt_id: &ModelAttemptId,
    transport_end: NativeTransportEnd,
    diagnostic_type: &'static str,
) -> Vec<ProviderEvent> {
    protocol_failure_events_with_message(attempt_id, transport_end, diagnostic_type, None)
}

pub(crate) fn protocol_failure_events_with_detail(
    attempt_id: &ModelAttemptId,
    transport_end: NativeTransportEnd,
    diagnostic_type: &'static str,
    detail: &'static str,
) -> Vec<ProviderEvent> {
    protocol_failure_events_with_message(attempt_id, transport_end, diagnostic_type, Some(detail))
}

pub(crate) fn documented_snapshot(target: &ProviderTargetV1) -> Option<&'static str> {
    if target.endpoint().base_path() != "/v1" {
        return None;
    }
    let snapshot = match (
        target.provider_kind().as_str(),
        target.api_surface().name(),
        target.api_surface().revision(),
        target.endpoint().origin(),
    ) {
        ("openai", "responses", "responses-v1", "https://api.openai.com") => {
            match target.model().as_str() {
                "gpt-4o" => "gpt-4o-2024-08-06",
                "gpt-4o-mini" => "gpt-4o-mini-2024-07-18",
                "gpt-4.1" => "gpt-4.1-2025-04-14",
                "gpt-4.1-mini" => "gpt-4.1-mini-2025-04-14",
                "gpt-5" => "gpt-5-2025-08-07",
                "gpt-5-mini" => "gpt-5-mini-2025-08-07",
                "gpt-5.1" => "gpt-5.1-2025-11-13",
                "gpt-5.2" => "gpt-5.2-2025-12-11",
                "gpt-5.4" => "gpt-5.4-2026-03-05",
                "gpt-5.4-mini" => "gpt-5.4-mini-2026-03-17",
                "gpt-5.5" => "gpt-5.5-2026-04-23",
                _ => return None,
            }
        }
        ("anthropic", "messages", "2023-06-01", "https://api.anthropic.com") => {
            match target.model().as_str() {
                "claude-haiku-4-5" => "claude-haiku-4-5-20251001",
                "claude-sonnet-4-5" => "claude-sonnet-4-5-20250929",
                "claude-opus-4-5" => "claude-opus-4-5-20251101",
                _ => return None,
            }
        }
        _ => return None,
    };
    Some(snapshot)
}

/// Conflicting or malformed reports cannot be attributed to one serving model.
#[derive(Default, Clone)]
pub(crate) struct ReportedModel {
    model: Option<ProviderModelIdentity>,
    inconsistent: bool,
}

impl ReportedModel {
    pub(crate) fn observe(&mut self, value: Option<&str>) {
        if self.inconsistent {
            return;
        }
        if let Some(model) = &self.model {
            self.inconsistent = value != Some(model.as_str());
            return;
        }
        self.model = value
            .filter(|id| id.trim() == *id && !id.chars().any(char::is_control))
            .and_then(|id| ProviderModelIdentity::new(id).ok());
        self.inconsistent = self.model.is_none();
    }

    pub(crate) fn model(&self) -> Option<&ProviderModelIdentity> {
        self.model.as_ref().filter(|_| !self.inconsistent)
    }

    /// Resolve a documented alias only for the current response. The next
    /// request still targets the user's selection, which may be a moving alias.
    pub(crate) fn verified_snapshot(&self, target: &ProviderTargetV1) -> Option<ProviderTargetV1> {
        let model = self.model()?;
        let snapshot = documented_snapshot(target)?;
        (model.as_str() == snapshot).then(|| target.with_model(model.clone()))
    }

    pub(crate) fn consistent(&self) -> bool {
        !self.inconsistent
    }

    pub(crate) fn mismatches(&self, requested: &str) -> bool {
        self.inconsistent
            || self
                .model
                .as_ref()
                .is_some_and(|model| model.as_str() != requested)
    }

    pub(crate) fn attach(
        self,
        target: &ProviderTargetV1,
        mut events: Vec<ProviderEvent>,
    ) -> Vec<ProviderEvent> {
        let reported = if self.inconsistent { None } else { self.model };
        if let Some(ProviderEvent::Terminal { terminal, .. }) = events.last_mut() {
            *terminal = terminal
                .clone()
                .with_models(ProviderRequestModels::new(target.model().clone(), reported));
        }
        events
    }
}

pub(crate) fn model_mismatch_events(
    attempt_id: &ModelAttemptId,
    transport_end: NativeTransportEnd,
    diagnostic_type: &'static str,
    usage: Option<ProviderUsage>,
) -> Vec<ProviderEvent> {
    let mut events = protocol_failure_events_with_detail(
        attempt_id,
        transport_end,
        diagnostic_type,
        "The reported model does not match the requested model",
    );
    if let Some(usage) = usage {
        events.insert(
            0,
            ProviderEvent::UsageObserved {
                attempt_id: attempt_id.clone(),
                usage,
            },
        );
    }
    events
}

fn protocol_failure_events_with_message(
    attempt_id: &ModelAttemptId,
    transport_end: NativeTransportEnd,
    diagnostic_type: &'static str,
    failure_message: Option<&'static str>,
) -> Vec<ProviderEvent> {
    let diagnostic = ProviderDiagnostic::new(
        diagnostic_type,
        ProviderDiagnosticDisposition::RejectedUnsafe,
    )
    .expect("static Provider diagnostic type is valid");
    let terminal = if transport_end == NativeTransportEnd::CleanEof {
        match failure_message {
            Some(message) => ProviderTerminal::failed(
                SafeProviderError::new(
                    ProviderFailureClass::UnsupportedCapability,
                    "unsupported_capability",
                    message,
                )
                .expect("static Provider failure detail is bounded"),
            ),
            None => classified_failure("unsupported_lifecycle"),
        }
    } else {
        terminal_for_missing_proof(transport_end)
    };
    vec![
        ProviderEvent::DiagnosticObserved {
            attempt_id: attempt_id.clone(),
            diagnostic,
        },
        ProviderEvent::TransportEnded {
            attempt_id: attempt_id.clone(),
        },
        ProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal,
        },
    ]
}

// Incomplete arguments must not obscure a confirmed stop reason or reported
// usage when Core validates the size of tool proposals.
pub(crate) fn discard_unfinished_tools(events: &mut Vec<ProviderEvent>) {
    events.retain(|event| {
        !matches!(
            event,
            ProviderEvent::ToolCallStarted { .. }
                | ProviderEvent::ToolArgumentsDelta { .. }
                | ProviderEvent::ToolCallFinalized { .. }
        )
    });
}

pub(crate) fn terminal_for_missing_proof(transport_end: NativeTransportEnd) -> ProviderTerminal {
    match transport_end {
        NativeTransportEnd::LocalAbort => ProviderTerminal::local_transport_abort(),
        NativeTransportEnd::CleanEof
        | NativeTransportEnd::Pending
        | NativeTransportEnd::IoError => ProviderTerminal::abnormal_eof(),
    }
}

// httpdate 1.0.3 formatting panics at or after 10000-01-01 UTC.
pub(crate) const HTTPDATE_MAX_UNIX_SECONDS: u64 = 253_402_300_800;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NormalizedRetryAfter {
    pub(crate) utc: String,
    pub(crate) not_before_unix_ms: u64,
}

pub(crate) fn parse_retry_after(value: &str, now: SystemTime) -> Result<NormalizedRetryAfter, ()> {
    let value = value.trim_matches([' ', '\t']);
    let deadline = if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        let seconds = value.parse::<u64>().map_err(|_| ())?;
        now.checked_add(Duration::from_secs(seconds)).ok_or(())?
    } else {
        httpdate::parse_http_date(value).map_err(|_| ())?
    };
    let deadline = round_up_to_http_date_second(deadline).ok_or(())?;
    let utc = normalized_http_date(deadline).ok_or(())?;
    let elapsed = deadline.duration_since(UNIX_EPOCH).map_err(|_| ())?;
    let not_before_unix_ms = elapsed.as_millis().try_into().map_err(|_| ())?;
    Ok(NormalizedRetryAfter {
        utc,
        not_before_unix_ms,
    })
}

fn normalized_http_date(deadline: SystemTime) -> Option<String> {
    let seconds_since_epoch = deadline.duration_since(UNIX_EPOCH).ok()?.as_secs();
    if seconds_since_epoch >= HTTPDATE_MAX_UNIX_SECONDS {
        return None;
    }
    Some(httpdate::fmt_http_date(deadline))
}

fn round_up_to_http_date_second(deadline: SystemTime) -> Option<SystemTime> {
    let subsecond_nanos = deadline.duration_since(UNIX_EPOCH).ok()?.subsec_nanos();
    if subsecond_nanos == 0 {
        return Some(deadline);
    }
    deadline.checked_add(Duration::from_nanos(u64::from(
        1_000_000_000 - subsecond_nanos,
    )))
}

pub(crate) fn limit_class(code: &str) -> Option<ProviderFailureClass> {
    match code {
        "rate_limit" | "rate_limit_error" | "rate_limit_exceeded" => {
            Some(ProviderFailureClass::RateLimit)
        }
        "billing_error" | "insufficient_quota" | "quota_exceeded" => {
            Some(ProviderFailureClass::QuotaOrBilling)
        }
        _ => None,
    }
}

// A spend limit can be wrapped in a generic rate-limit error. Resolve the
// structured billing evidence before considering any temporary restriction.
pub(crate) fn openai_error_code(error: &Value) -> &str {
    let code = error.get("code").and_then(Value::as_str);
    let kind = error.get("type").and_then(Value::as_str);
    if [code, kind].into_iter().flatten().any(|value| {
        matches!(
            value,
            "credit_balance_exhausted"
                | "api_key_spend_limit_exceeded"
                | "organization_spend_limit_exceeded"
                | "project_spend_limit_exceeded"
                | "organization_usage_limit_exceeded"
        ) || limit_class(value) == Some(ProviderFailureClass::QuotaOrBilling)
    }) {
        return "insufficient_quota";
    }
    code.or(kind).unwrap_or("provider_error")
}

pub(crate) fn anthropic_error_code(error: &Value) -> &str {
    if error.pointer("/details/error_code").and_then(Value::as_str)
        == Some("enforced_spend_limit_reached")
    {
        return "insufficient_quota";
    }
    if error["type"] == "invalid_request_error"
        && error["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("prompt is too long:"))
    {
        return "context_length_exceeded";
    }
    error
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("provider_error")
}

pub(crate) fn gemini_input_overflow(error: &Value) -> bool {
    error["code"] == 400
        && error["status"] == "INVALID_ARGUMENT"
        && error["message"].as_str().is_some_and(|message| {
            message.starts_with("The input token count ")
                && message.contains(" exceeds the maximum number of tokens allowed ")
        })
}

pub(crate) fn request_limit(code: &str) -> Option<(&'static str, &'static str)> {
    match code {
        "context_length_exceeded" | "model_context_window_exceeded" => Some((
            "context_length_exceeded",
            "Provider input exceeds the model's context window",
        )),
        "request_too_large" | "request_too_large_error" => Some((
            "request_too_large",
            "Provider rejected the request because its payload is too large",
        )),
        _ => None,
    }
}

fn stream_retry_time(headers: &Value) -> Option<String> {
    let mut values = headers
        .as_object()?
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case("retry-after"));
    let (_, value) = values.next()?;
    if values.next().is_some() {
        return None;
    }
    Some(
        parse_retry_after(value.as_str()?, SystemTime::now())
            .ok()?
            .utc,
    )
}

pub(crate) fn classified_failure(code: &str) -> ProviderTerminal {
    classified_stream_failure(code, None)
}

pub(crate) fn classified_stream_failure(code: &str, headers: Option<&Value>) -> ProviderTerminal {
    let normalized = code.to_ascii_lowercase();
    if let Some((code, message)) = request_limit(&normalized) {
        let error = SafeProviderError::new(ProviderFailureClass::InvalidRequest, code, message)
            .expect("static request limit message is bounded");
        return ProviderTerminal::failed(error);
    }
    let class = match normalized.as_str() {
        "network_error" | "transport_error" => ProviderFailureClass::Transport,
        "authentication_error" | "invalid_api_key" | "unauthorized" => {
            ProviderFailureClass::Authentication
        }
        "overloaded" | "overloaded_error" | "service_unavailable" => ProviderFailureClass::Overload,
        "invalid_function_call"
        | "invalid_request"
        | "invalid_request_error"
        | "malformed_function_call"
        | "missing_thought_signature"
        | "too_many_tool_calls"
        | "unexpected_tool_call" => ProviderFailureClass::InvalidRequest,
        "content_filter" | "content_filter_error" | "safety" => {
            ProviderFailureClass::ContentOrSafetyFilter
        }
        "unsupported_capability" | "unsupported_lifecycle" => {
            ProviderFailureClass::UnsupportedCapability
        }
        _ => limit_class(&normalized).unwrap_or(ProviderFailureClass::ProviderError),
    };
    let (safe_code, safe_message) = match class {
        ProviderFailureClass::Transport => ("transport", "Provider transport failed"),
        ProviderFailureClass::Authentication => {
            ("authentication", "Provider authentication failed")
        }
        ProviderFailureClass::RateLimit => ("rate_limit", "Provider rate limit was reached"),
        ProviderFailureClass::QuotaOrBilling => (
            "quota_or_billing",
            "Provider quota or billing blocked the request",
        ),
        ProviderFailureClass::Overload => ("overload", "Provider is overloaded"),
        ProviderFailureClass::InvalidRequest => {
            ("invalid_request", "Provider rejected the request shape")
        }
        ProviderFailureClass::ContentOrSafetyFilter => (
            "content_or_safety",
            "Provider content policy blocked the response",
        ),
        ProviderFailureClass::UnsupportedCapability if normalized == "unsupported_lifecycle" => {
            ("unsupported_lifecycle", "Provider lifecycle is unsupported")
        }
        ProviderFailureClass::UnsupportedCapability => (
            "unsupported_capability",
            "Provider lifecycle or capability is unsupported",
        ),
        ProviderFailureClass::ProviderError => ("provider_error", "Provider reported an error"),
    };
    // After a stream starts, the time is for display only. A new request
    // might repeat work or incur additional usage.
    let message = if class == ProviderFailureClass::RateLimit
        && let Some(time) = headers.and_then(stream_retry_time)
    {
        format!("{safe_message}. Retry-After is {time}.")
    } else {
        safe_message.to_owned()
    };
    ProviderTerminal::failed(
        SafeProviderError::new(class, safe_code, message)
            .expect("bounded static Provider failure fallbacks are valid"),
    )
}

pub(crate) fn require_target(
    target: &ProviderTargetV1,
    provider_kind: &str,
    surface: &str,
) -> Result<(), ProviderAdapterError> {
    if target.provider_kind().as_str() != provider_kind || target.api_surface().name() != surface {
        return Err(ProviderAdapterError::new(
            "Provider target does not match the native adapter surface",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_frames_support_lf_crlf_cr_and_join_multiple_data_lines() {
        for line_end in ["\n", "\r\n", "\r"] {
            let body = format!(
                "\u{feff}event: fixture{line_end}data: {{\"type\":\"fixture\",{line_end}data: \"value\":1}}{line_end}{line_end}: keepalive{line_end}"
            );
            let (frames, malformed_tail) =
                parse_sse_frames(&[body.into_bytes()], NativeTransportEnd::CleanEof)
                    .expect("complete SSE frame must decode");
            assert!(!malformed_tail);
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].event.as_deref(), Some("fixture"));
            assert_eq!(frames[0].value["type"], "fixture");
            assert_eq!(frames[0].value["value"], 1);
        }
    }

    #[test]
    fn incremental_sse_decoder_matches_canonical_across_utf8_crlf_and_multiline_boundaries() {
        let body = concat!(
            "\u{feff}event: fixture\r\n",
            "data: {\"text\":\"中\"\r\n",
            "data: ,\"value\":1}\r\n",
            "\r\n",
            "data: [DONE]\r\n",
            "\r\n",
        )
        .as_bytes();
        let (canonical, malformed_tail) =
            parse_sse_frames(&[body.to_vec()], NativeTransportEnd::CleanEof)
                .expect("canonical SSE fixture must decode");
        assert!(!malformed_tail);

        let mut decoder = NativeSseDecoder::new();
        let mut incremental = Vec::new();
        for byte in body {
            incremental.extend(
                decoder
                    .push(std::slice::from_ref(byte))
                    .expect("incremental SSE fixture must decode"),
            );
        }

        assert_eq!(incremental, canonical);
        assert_eq!(incremental[0].value["text"], "中");
        assert_eq!(incremental[1].value, Value::String("[DONE]".to_owned()));
    }

    #[test]
    fn sse_prefix_retains_complete_frames_without_changing_existing_parser_errors() {
        let prefix = b"data: {\"value\":1}\n\n";
        for invalid in [
            b"data: {invalid}\n\n".as_slice(),
            b"data: \xff\n\n".as_slice(),
        ] {
            let mut joined = prefix.to_vec();
            joined.extend_from_slice(invalid);
            for chunks in [vec![joined], vec![prefix.to_vec(), invalid.to_vec()]] {
                let error = parse_sse_frames(&chunks, NativeTransportEnd::CleanEof).unwrap_err();
                let (frames, malformed, prefix_error) =
                    parse_sse_frames_with_prefix(&chunks, NativeTransportEnd::CleanEof).unwrap();
                assert_eq!(frames.len(), 1);
                assert_eq!(frames[0].value["value"], 1);
                assert!(malformed);
                assert_eq!(prefix_error, Some(error));

                let (frames, malformed) =
                    parse_sse_frames(&chunks, NativeTransportEnd::IoError).unwrap();
                assert_eq!(frames.len(), 1);
                assert!(malformed);
            }
        }

        let mixed = [
            prefix.to_vec(),
            b"data: {invalid}\n\n".to_vec(),
            b"data: \xff\n\n".to_vec(),
        ];
        let error = parse_sse_frames(&mixed, NativeTransportEnd::CleanEof).unwrap_err();
        assert_eq!(
            error.detail(),
            "native Provider exchange is not valid UTF-8"
        );
        let (frames, malformed, prefix_error) =
            parse_sse_frames_with_prefix(&mixed, NativeTransportEnd::CleanEof).unwrap();
        assert_eq!(frames.len(), 1);
        assert!(malformed);
        assert_eq!(prefix_error, Some(error));
    }
}
