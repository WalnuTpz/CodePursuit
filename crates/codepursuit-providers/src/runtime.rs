use crate::{
    CredentialBroker, HttpTransport, HttpTransportError, NativeProviderAdapter,
    ProviderToolDefinition, ProviderTransportCancellation, WorkspaceEgressGrant,
};
use codepursuit_core::{
    ContextBudgetConsumer, ContextBudgetError, ModelContextLimits, ProviderCancellationOutcome,
    ProviderEvent, ProviderPort, ProviderRequest, ProviderServiceTier, ProviderSpeed,
    ProviderTargetV1, RuntimePortError, RuntimePortErrorKind,
};
use codepursuit_protocol::{ModelAttemptId, ProviderLiveSignal, ProviderLiveToolCall, WorkspaceId};
use std::num::NonZeroU32;
use std::time::{SystemTime, UNIX_EPOCH};

enum Dispatch<'a> {
    Standard,
    ProbeBasic,
    ProbeNative,
    ProbeCancellation(&'a mut bool),
}

pub struct HttpProviderPort {
    workspace_id: WorkspaceId,
    target: ProviderTargetV1,
    adapter: Box<dyn NativeProviderAdapter>,
    transport: HttpTransport,
    grant: WorkspaceEgressGrant,
    broker: Box<dyn CredentialBroker>,
    cancellation: ProviderTransportCancellation,
    dispatch_prepared: bool,
    max_output_tokens: Option<NonZeroU32>,
}

impl HttpProviderPort {
    pub fn new(
        workspace_id: WorkspaceId,
        target: ProviderTargetV1,
        adapter: Box<dyn NativeProviderAdapter>,
        transport: HttpTransport,
        grant: WorkspaceEgressGrant,
        broker: Box<dyn CredentialBroker>,
    ) -> Self {
        let cancellation = transport.cancellation();
        Self {
            workspace_id,
            target,
            adapter,
            transport,
            grant,
            broker,
            cancellation,
            dispatch_prepared: false,
            max_output_tokens: None,
        }
    }

    pub fn max_output_tokens(mut self, limit: Option<NonZeroU32>) -> Self {
        self.max_output_tokens = limit;
        self
    }

    pub fn set_tool_directory(
        &mut self,
        tools: Vec<ProviderToolDefinition>,
    ) -> Result<(), RuntimePortError> {
        self.adapter
            .set_tool_directory(tools)
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }

    pub fn set_service_tier(
        &mut self,
        service_tier: Option<ProviderServiceTier>,
    ) -> Result<(), RuntimePortError> {
        self.adapter
            .set_service_tier(service_tier)
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }

    pub fn set_anthropic_speed(
        &mut self,
        speed: Option<ProviderSpeed>,
    ) -> Result<(), RuntimePortError> {
        self.adapter
            .set_anthropic_speed(speed)
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }

    pub fn context_budget_consumer(
        &self,
        limits: Option<ModelContextLimits>,
    ) -> Result<std::sync::Arc<dyn ContextBudgetConsumer>, RuntimePortError> {
        self.adapter
            .context_budget_consumer(self.max_output_tokens, limits)
            .map_err(|error: ContextBudgetError| RuntimePortError::new(error.to_string()))
    }

    /// Change request settings without changing credential or network scope.
    pub fn select_model(
        &mut self,
        model: codepursuit_core::ProviderModelIdentity,
        effort: Option<crate::NativeReasoningEffort>,
        anthropic_thinking: Option<crate::AnthropicThinking>,
        gemini_thinking: Option<crate::GeminiThinking>,
    ) -> Result<(), RuntimePortError> {
        if let Some(thinking) = anthropic_thinking.as_ref()
            && self.target.provider_kind().as_str() == "anthropic"
        {
            thinking
                .validate_for_output(self.max_output_tokens.map_or(
                    crate::anthropic::ANTHROPIC_DEFAULT_OUTPUT_TOKENS,
                    NonZeroU32::get,
                ))
                .map_err(|error| RuntimePortError::new(error.to_string()))?;
        }
        self.adapter
            .select_model(model.clone(), effort, anthropic_thinking, gemini_thinking)
            .map_err(|error| RuntimePortError::new(error.to_string()))?;
        self.target = self.target.with_model(model);
        self.grant.select_model(self.target.model().clone());
        Ok(())
    }

    pub fn prepare_dispatch(&mut self) -> ProviderTransportCancellation {
        self.cancellation.reset();
        self.dispatch_prepared = true;
        self.cancellation.clone()
    }

    /// Check the current model dispatch scope and credential without sending a request.
    pub fn check_successor_request_ready(&mut self) -> Result<(), RuntimePortError> {
        let now_unix_ms = unix_milliseconds().map_err(runtime_transport_error)?;
        self.transport
            .check_successor_request_ready(
                &self.workspace_id,
                &self.target,
                &self.grant,
                self.broker.as_mut(),
                now_unix_ms,
            )
            .map_err(runtime_transport_error)
    }

    pub fn list_models(&mut self) -> Result<Vec<crate::AvailableModel>, RuntimePortError> {
        if !std::mem::take(&mut self.dispatch_prepared) {
            self.cancellation.reset();
        }
        self.transport
            .list_models(
                &self.workspace_id,
                &self.target,
                &self.grant,
                self.broker.as_mut(),
                unix_milliseconds,
            )
            .map_err(|error| RuntimePortError::new(error.to_string()))
    }

    pub fn send_with_live(
        &mut self,
        request: ProviderRequest,
        sink: &mut dyn FnMut(ProviderLiveSignal),
    ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.send_inner(request, Some(sink), Dispatch::Standard)
    }

    /// Only the opt-in probe asks for encrypted reasoning to exercise stateless replay.
    pub fn send_extended_probe(
        &mut self,
        request: ProviderRequest,
        sink: &mut dyn FnMut(ProviderLiveSignal),
    ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.send_inner(request, Some(sink), Dispatch::ProbeBasic)
    }

    pub fn send_native_probe(
        &mut self,
        request: ProviderRequest,
    ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.send_inner(request, None, Dispatch::ProbeNative)
    }

    pub fn send_cancellation_probe(
        &mut self,
        request: ProviderRequest,
    ) -> Result<(bool, Vec<ProviderEvent>), RuntimePortError> {
        let mut attempted = false;
        let events = self.send_inner(
            request,
            Some(&mut |_| {}),
            Dispatch::ProbeCancellation(&mut attempted),
        )?;
        Ok((attempted, events))
    }

    fn send_inner(
        &mut self,
        request: ProviderRequest,
        sink: Option<&mut dyn FnMut(ProviderLiveSignal)>,
        dispatch: Dispatch<'_>,
    ) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        if !std::mem::take(&mut self.dispatch_prepared) {
            self.cancellation.reset();
        }
        let attempt_id = request_attempt_id(&request).clone();
        let mut encoded_request = self
            .adapter
            .encode_request(&request, self.max_output_tokens)
            .map_err(|error| {
                RuntimePortError::with_kind(
                    RuntimePortErrorKind::ProviderDispatchNotStarted,
                    error.to_string(),
                )
            })?;
        encoded_request
            .require_target(&self.target)
            .map_err(|error| {
                RuntimePortError::with_kind(
                    RuntimePortErrorKind::ProviderDispatchNotStarted,
                    error.to_string(),
                )
            })?;
        if matches!(dispatch, Dispatch::ProbeBasic)
            && self.target.provider_kind().as_str() == "openai"
            && self.target.api_surface().name() == "responses"
        {
            let mut body: serde_json::Value = serde_json::from_slice(encoded_request.body())
                .expect("the Responses adapter encodes JSON");
            body["include"] = serde_json::json!(["reasoning.encrypted_content"]);
            encoded_request =
                crate::request::encode_json_request(&self.target, &body).map_err(|error| {
                    RuntimePortError::with_kind(
                        RuntimePortErrorKind::ProviderDispatchNotStarted,
                        error.to_string(),
                    )
                })?;
        }
        if matches!(dispatch, Dispatch::ProbeNative)
            && !encoded_request.carries_native_probe_state()
        {
            return Err(RuntimePortError::with_kind(
                RuntimePortErrorKind::ProviderDispatchNotStarted,
                "The encoded probe lacks native replay state.",
            ));
        }
        let exchange = match sink {
            Some(sink) => {
                let mut latest = ProviderLiveSignal::new(
                    attempt_id.clone(),
                    String::new(),
                    String::new(),
                    Vec::new(),
                );
                let mut live_preview = self.adapter.live_preview_for_request(&request, &attempt_id);
                let mut seen_chunks = 0usize;
                let mut response_bytes = 0u64;
                let mut cancellation_probe = match dispatch {
                    Dispatch::ProbeCancellation(attempted) => Some(attempted),
                    _ => None,
                };
                let mut chunks_received = |chunks: &[Vec<u8>]| {
                    for chunk in &chunks[seen_chunks..] {
                        response_bytes += chunk.len() as u64;
                    }
                    seen_chunks = chunks.len();
                    if let Some(preview) = live_preview.as_mut() {
                        let events = preview.push(chunks).unwrap_or_default();
                        publish_incremental_live_signal(&events, response_bytes, &mut latest, sink);
                    } else {
                        let events = self
                            .adapter
                            .normalize_live_preview(&attempt_id, chunks)
                            .unwrap_or_default();
                        publish_live_signal(
                            &attempt_id,
                            &events,
                            response_bytes,
                            &mut latest,
                            sink,
                        );
                    }
                    if cancellation_probe.is_some()
                        && !latest.assistant_text.trim().is_empty()
                        && let Some(attempted) = cancellation_probe.take()
                    {
                        // The first callback can already contain the entire response.
                        // A later event may end mid-codepoint. Only the completed
                        // SSE frames can prove that no interrupt is needed.
                        let mut frames = chunks.concat();
                        let end = frames
                            .windows(2)
                            .rposition(|pair| matches!(pair, b"\n\n" | b"\n\r" | b"\r\r"))
                            .map_or(0, |start| start + 2);
                        frames.truncate(end);
                        let prefix = self.adapter.normalize_for_encoded_request(
                            &request,
                            &encoded_request,
                            &self.target,
                            &attempt_id,
                            &[frames],
                            crate::NativeTransportEnd::CleanEof,
                        );
                        if matches!(prefix.last(), Some(ProviderEvent::Terminal { terminal, .. })
                            if matches!(terminal.cause(), Some(codepursuit_core::ProviderTerminalCause::AbnormalEof)))
                        {
                            *attempted = true;
                            self.cancellation.cancel();
                        }
                    }
                };
                self.transport.exchange_with_chunks(
                    &self.workspace_id,
                    &self.target,
                    &self.grant,
                    &encoded_request,
                    self.broker.as_mut(),
                    unix_milliseconds,
                    &mut chunks_received,
                )
            }
            None => self.transport.exchange(
                &self.workspace_id,
                &self.target,
                &self.grant,
                &encoded_request,
                self.broker.as_mut(),
                unix_milliseconds,
            ),
        };
        match exchange {
            Ok(exchange) => Ok(exchange.normalize_for_encoded_request(
                self.adapter.as_ref(),
                &request,
                &encoded_request,
                &self.target,
                &attempt_id,
            )),
            Err(
                error @ (HttpTransportError::RedirectRejected
                | HttpTransportError::ResponseTooLarge),
            ) => Ok(vec![
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id,
                    terminal: codepursuit_core::ProviderTerminal::unknown_lifecycle(
                        error.to_string(),
                    )
                    .expect("transport limit errors contain only bounded static text")
                    .with_models(codepursuit_core::ProviderRequestModels::new(
                        self.target.model().clone(),
                        None,
                    )),
                },
            ]),
            Err(error) => Err(runtime_transport_error(error)),
        }
    }
}

impl ProviderPort for HttpProviderPort {
    fn send(&mut self, request: ProviderRequest) -> Result<Vec<ProviderEvent>, RuntimePortError> {
        self.send_inner(request, None, Dispatch::Standard)
    }

    fn cancel(
        &mut self,
        _attempt_id: &ModelAttemptId,
    ) -> Result<ProviderCancellationOutcome, RuntimePortError> {
        self.cancellation.cancel();
        Ok(ProviderCancellationOutcome::LocalTransportAborted)
    }
}

fn live_signal(
    attempt_id: &ModelAttemptId,
    events: &[ProviderEvent],
    response_bytes: u64,
) -> ProviderLiveSignal {
    let mut assistant_text = String::new();
    let mut public_reasoning = String::new();
    let mut tool_calls: Vec<ProviderLiveToolCall> = Vec::new();
    for event in events {
        match event {
            ProviderEvent::AssistantTextDelta { fragment, .. } => {
                assistant_text.push_str(fragment);
            }
            ProviderEvent::PublicReasoningDelta { fragment, .. } => {
                public_reasoning.push_str(fragment);
            }
            ProviderEvent::ToolCallStarted {
                tool_call_id, name, ..
            } => tool_calls.push(ProviderLiveToolCall {
                tool_call_id: tool_call_id.clone(),
                name: name.clone(),
                arguments: String::new(),
            }),
            ProviderEvent::ToolArgumentsDelta {
                tool_call_id,
                fragment,
                ..
            } => {
                tool_calls
                    .iter_mut()
                    .find(|tool| tool.tool_call_id == *tool_call_id)
                    .expect("Provider Tool arguments follow their start")
                    .arguments
                    .push_str(fragment);
            }
            _ => {}
        }
    }
    let mut signal = ProviderLiveSignal::new(
        attempt_id.clone(),
        assistant_text,
        public_reasoning,
        tool_calls,
    );
    signal.response_bytes = response_bytes;
    signal
}

fn publish_live_signal(
    attempt_id: &ModelAttemptId,
    events: &[ProviderEvent],
    response_bytes: u64,
    latest: &mut ProviderLiveSignal,
    sink: &mut dyn FnMut(ProviderLiveSignal),
) {
    let mut signal = live_signal(attempt_id, events, response_bytes);
    if events.is_empty() {
        signal.assistant_text.clone_from(&latest.assistant_text);
        signal.public_reasoning.clone_from(&latest.public_reasoning);
        signal.tool_calls.clone_from(&latest.tool_calls);
    }
    if signal != *latest {
        *latest = signal.clone();
        sink(signal);
    }
}

fn publish_incremental_live_signal(
    events: &[ProviderEvent],
    response_bytes: u64,
    latest: &mut ProviderLiveSignal,
    sink: &mut dyn FnMut(ProviderLiveSignal),
) {
    let mut signal = latest.clone();
    signal.response_bytes = response_bytes;
    for event in events {
        match event {
            ProviderEvent::AssistantTextDelta { fragment, .. } => {
                signal.assistant_text.push_str(fragment);
            }
            ProviderEvent::PublicReasoningDelta { fragment, .. } => {
                signal.public_reasoning.push_str(fragment);
            }
            ProviderEvent::ToolCallStarted {
                tool_call_id, name, ..
            } => signal.tool_calls.push(ProviderLiveToolCall {
                tool_call_id: tool_call_id.clone(),
                name: name.clone(),
                arguments: String::new(),
            }),
            ProviderEvent::ToolArgumentsDelta {
                tool_call_id,
                fragment,
                ..
            } => {
                signal
                    .tool_calls
                    .iter_mut()
                    .find(|tool| tool.tool_call_id == *tool_call_id)
                    .expect("Provider Tool arguments follow their start")
                    .arguments
                    .push_str(fragment);
            }
            _ => {}
        }
    }
    if signal != *latest {
        *latest = signal.clone();
        sink(signal);
    }
}

fn request_attempt_id(request: &ProviderRequest) -> &ModelAttemptId {
    match request {
        ProviderRequest::Start { attempt_id, .. }
        | ProviderRequest::Continue { attempt_id, .. }
        | ProviderRequest::NativeContinuation { attempt_id, .. } => attempt_id,
    }
}

fn unix_milliseconds() -> Result<u64, HttpTransportError> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| HttpTransportError::SystemTimeBeforeUnixEpoch)?;
    elapsed
        .as_millis()
        .try_into()
        .map_err(|_| HttpTransportError::SystemTimeOutOfRange)
}

fn runtime_transport_error(error: HttpTransportError) -> RuntimePortError {
    let kind = match error {
        HttpTransportError::InvalidModelListResponse
        | HttpTransportError::ModelDiscoveryHttpStatus { .. }
        | HttpTransportError::ModelDiscoveryTransport
        | HttpTransportError::ModelDiscoveryCredentialChanged
        | HttpTransportError::ModelDiscoveryCancelled => {
            unreachable!("model discovery does not dispatch a model attempt")
        }
        HttpTransportError::RedirectRejected | HttpTransportError::ResponseTooLarge => {
            RuntimePortErrorKind::ProviderDispatchOutcomeUnknown
        }
        HttpTransportError::InvalidEndpointTarget
        | HttpTransportError::UnsupportedSurface
        | HttpTransportError::SystemTimeBeforeUnixEpoch
        | HttpTransportError::SystemTimeOutOfRange
        | HttpTransportError::EgressDenied
        | HttpTransportError::EgressExpired { .. }
        | HttpTransportError::CancelledBeforeDispatch
        | HttpTransportError::CredentialUnavailable
        | HttpTransportError::CredentialTargetMismatch
        | HttpTransportError::InvalidCredential
        | HttpTransportError::DnsResolutionFailed
        | HttpTransportError::DnsResolutionTimeout
        | HttpTransportError::RequestTooLarge => RuntimePortErrorKind::ProviderDispatchNotStarted,
    };
    RuntimePortError::with_kind(kind, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use codepursuit_protocol::{AssistantItemId, ToolCallId};

    fn assert_send<T: Send>() {}

    #[test]
    fn https_provider_port_can_run_in_a_dispatch_worker() {
        assert_send::<HttpProviderPort>();
    }

    #[test]
    fn only_post_dispatch_transport_failures_are_outcome_unknown() {
        for error in [
            HttpTransportError::RedirectRejected,
            HttpTransportError::ResponseTooLarge,
        ] {
            assert_eq!(
                runtime_transport_error(error).kind(),
                &RuntimePortErrorKind::ProviderDispatchOutcomeUnknown
            );
        }
        for error in [
            HttpTransportError::InvalidEndpointTarget,
            HttpTransportError::UnsupportedSurface,
            HttpTransportError::SystemTimeBeforeUnixEpoch,
            HttpTransportError::SystemTimeOutOfRange,
            HttpTransportError::EgressDenied,
            HttpTransportError::EgressExpired {
                expires_at_unix_ms: 50_000,
            },
            HttpTransportError::CancelledBeforeDispatch,
            HttpTransportError::CredentialUnavailable,
            HttpTransportError::CredentialTargetMismatch,
            HttpTransportError::InvalidCredential,
            HttpTransportError::DnsResolutionFailed,
            HttpTransportError::DnsResolutionTimeout,
            HttpTransportError::RequestTooLarge,
        ] {
            assert_eq!(
                runtime_transport_error(error.clone()).kind(),
                &RuntimePortErrorKind::ProviderDispatchNotStarted,
                "{error:?} must not claim that an HTTP dispatch started",
            );
        }
        assert_eq!(
            runtime_transport_error(HttpTransportError::EgressExpired {
                expires_at_unix_ms: 50_000,
            })
            .detail(),
            "Workspace egress grant expired at Unix time 50000 ms"
        );
        assert_eq!(
            runtime_transport_error(HttpTransportError::SystemTimeBeforeUnixEpoch).detail(),
            "system time is before the Unix epoch"
        );
        assert_eq!(
            runtime_transport_error(HttpTransportError::SystemTimeOutOfRange).detail(),
            "system time exceeds the Provider grant clock"
        );
    }

    #[test]
    fn live_signal_accumulates_only_provisional_content() {
        let attempt_id = ModelAttemptId::new("live-attempt").unwrap();
        let assistant_item_id = AssistantItemId::new("live-assistant").unwrap();
        let tool_call_id = ToolCallId::new("live-call").unwrap();
        let signal = live_signal(
            &attempt_id,
            &[
                ProviderEvent::AssistantTextDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id: assistant_item_id.clone(),
                    fragment: "hel".to_owned(),
                },
                ProviderEvent::PublicReasoningDelta {
                    attempt_id: attempt_id.clone(),
                    assistant_item_id,
                    fragment: "why".to_owned(),
                },
                ProviderEvent::ToolCallStarted {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    name: "workspace.read".to_owned(),
                },
                ProviderEvent::ToolArgumentsDelta {
                    attempt_id: attempt_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    fragment: "{\"path\":\"".to_owned(),
                },
                ProviderEvent::ToolArgumentsDelta {
                    attempt_id: attempt_id.clone(),
                    tool_call_id,
                    fragment: "README.md\"}".to_owned(),
                },
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id: attempt_id.clone(),
                    terminal: codepursuit_core::ProviderTerminal::abnormal_eof(),
                },
            ],
            42,
        );
        assert_eq!(signal.attempt_id, attempt_id);
        assert_eq!(signal.assistant_text, "hel");
        assert_eq!(signal.public_reasoning, "why");
        assert_eq!(signal.response_bytes, 42);
        assert_eq!(
            signal.tool_calls,
            vec![ProviderLiveToolCall {
                tool_call_id: ToolCallId::new("live-call").unwrap(),
                name: "workspace.read".to_owned(),
                arguments: r#"{"path":"README.md"}"#.to_owned(),
            }]
        );
    }

    #[test]
    fn live_signal_publishes_provisional_retraction_once() {
        let attempt_id = ModelAttemptId::new("live-retraction-attempt").unwrap();
        let assistant_item_id = AssistantItemId::new("live-retraction-assistant").unwrap();
        let mut latest =
            ProviderLiveSignal::new(attempt_id.clone(), String::new(), String::new(), Vec::new());
        let mut emitted = Vec::new();
        publish_live_signal(
            &attempt_id,
            &[ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id,
                fragment: "provisional".to_owned(),
            }],
            12,
            &mut latest,
            &mut |signal| emitted.push(signal),
        );
        let retracted = [ProviderEvent::Terminal {
            attempt_id: attempt_id.clone(),
            terminal: codepursuit_core::ProviderTerminal::abnormal_eof(),
        }];
        publish_live_signal(&attempt_id, &retracted, 12, &mut latest, &mut |signal| {
            emitted.push(signal)
        });
        publish_live_signal(&attempt_id, &retracted, 12, &mut latest, &mut |signal| {
            emitted.push(signal)
        });

        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[0].assistant_text, "provisional");
        assert!(emitted[1].assistant_text.is_empty());
        assert!(emitted[1].public_reasoning.is_empty());
        assert!(emitted[1].tool_calls.is_empty());
        assert_eq!(emitted[1].response_bytes, 12);
    }

    #[test]
    fn live_signal_keeps_visible_content_when_new_bytes_have_no_preview() {
        let attempt_id = ModelAttemptId::new("live-partial-attempt").unwrap();
        let assistant_item_id = AssistantItemId::new("live-partial-assistant").unwrap();
        let mut latest =
            ProviderLiveSignal::new(attempt_id.clone(), String::new(), String::new(), Vec::new());
        let mut emitted = Vec::new();
        publish_live_signal(
            &attempt_id,
            &[ProviderEvent::AssistantTextDelta {
                attempt_id: attempt_id.clone(),
                assistant_item_id,
                fragment: "already public".to_owned(),
            }],
            16,
            &mut latest,
            &mut |signal| emitted.push(signal),
        );
        publish_live_signal(&attempt_id, &[], 24, &mut latest, &mut |signal| {
            emitted.push(signal)
        });
        publish_live_signal(&attempt_id, &[], 24, &mut latest, &mut |signal| {
            emitted.push(signal)
        });

        assert_eq!(emitted.len(), 2);
        assert_eq!(emitted[1].assistant_text, "already public");
        assert_eq!(emitted[1].response_bytes, 24);
    }
}
