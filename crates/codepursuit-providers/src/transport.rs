use crate::common::{
    MAX_NATIVE_EXCHANGE_BYTES, MAX_NATIVE_REQUEST_BYTES, NormalizedRetryAfter,
    anthropic_error_code, classified_failure, limit_class, openai_error_code, parse_retry_after,
    request_limit,
};
use crate::model_discovery::{
    AvailableModel, ModelListPage, ModelListProtocol, parse_page, protocol_for,
};
use crate::request::EncodedProviderRequest;
use crate::{NativeProviderAdapter, NativeTransportEnd};
use codepursuit_core::{
    ProviderDiagnostic, ProviderDiagnosticDisposition, ProviderEvent, ProviderFailureClass,
    ProviderRequest, ProviderRetryAdvice, ProviderTargetV1, ProviderTerminal,
    ProviderTerminalCause, SafeProviderError,
};
use codepursuit_platform::{AbortableTcpConnector, SocketCancellation};
use codepursuit_protocol::{ModelAttemptId, WorkspaceId};
use std::error::Error;
use std::fmt;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use ureq::Error as UreqError;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{Connector, NextTimeout, RustlsConnector};

const HTTPS_RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
const HTTPS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTPS_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const LOOPBACK_HTTP_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const RESPONSE_CHUNK_BYTES: usize = 16 * 1024;
const MAX_HTTP_ERROR_BODY_BYTES: usize = 16 * 1024;
const HTTP_ERROR_BODY_DEADLINE: Duration = Duration::from_secs(2);
const LIVE_CHUNK_BATCH_BYTES: usize = 4 * 1024;
const LIVE_CHUNK_MAX_DELAY: Duration = Duration::from_millis(50);
const MAX_CREDENTIAL_BYTES: usize = 4 * 1024;
type LimitErrorCode = fn(&serde_json::Value) -> &str;

const DIAGNOSTIC_DNS_RESOLUTION_FAILED: &str = "https_transport.dns_resolution_failed";
const DIAGNOSTIC_DNS_RESOLUTION_TIMEOUT: &str = "https_transport.dns_resolution_timeout";
const DIAGNOSTIC_CONNECTION_TIMEOUT: &str = "https_transport.connection_timeout";
const DIAGNOSTIC_REQUEST_TIMEOUT: &str = "https_transport.request_timeout";
const DIAGNOSTIC_TLS_FAILED: &str = "https_transport.tls_failed";
const DIAGNOSTIC_CONNECTION_FAILED: &str = "https_transport.connection_failed";
const DIAGNOSTIC_RESPONSE_READ_TIMEOUT: &str = "https_transport.response_read_timeout";
const DIAGNOSTIC_RESPONSE_READ_FAILED: &str = "https_transport.response_read_failed";
const DIAGNOSTIC_TRANSPORT_FAILED: &str = "https_transport.failed";

struct LiveChunkCadence {
    reported_bytes: usize,
    last_reported_at: Instant,
}

impl LiveChunkCadence {
    fn new(now: Instant) -> Self {
        Self {
            reported_bytes: 0,
            last_reported_at: now,
        }
    }

    fn take_due(&mut self, total: usize, now: Instant) -> bool {
        if total > MAX_NATIVE_EXCHANGE_BYTES || total <= self.reported_bytes {
            return false;
        }
        // Preview adapters currently parse the accumulated response. Coalesce fast
        // reads geometrically, while still refreshing slow streams on the timer.
        if total - self.reported_bytes < LIVE_CHUNK_BATCH_BYTES.max(total / 16)
            && now.saturating_duration_since(self.last_reported_at) < LIVE_CHUNK_MAX_DELAY
        {
            return false;
        }
        self.reported_bytes = total;
        self.last_reported_at = now;
        true
    }

    fn take_tail(&mut self, total: usize) -> bool {
        if total > MAX_NATIVE_EXCHANGE_BYTES || total <= self.reported_bytes {
            return false;
        }
        self.reported_bytes = total;
        true
    }
}

enum ResponseRead {
    Chunk(Vec<u8>),
    End(io::Result<()>),
}

struct ResponseReaderGuard {
    receiver: Option<mpsc::Receiver<ResponseRead>>,
    socket: SocketCancellation,
}

impl Drop for ResponseReaderGuard {
    fn drop(&mut self) {
        if let Some(receiver) = self.receiver.take() {
            drop(receiver);
            self.socket.cancel();
        }
    }
}

pub struct WorkspaceEgressGrant {
    workspace_id: WorkspaceId,
    target: ProviderTargetV1,
    expires_at_unix_ms: u64,
}

impl WorkspaceEgressGrant {
    pub(crate) fn select_model(&mut self, model: codepursuit_core::ProviderModelIdentity) {
        self.target = self.target.with_model(model);
    }

    pub fn new(
        workspace_id: WorkspaceId,
        target: ProviderTargetV1,
        expires_at_unix_ms: u64,
    ) -> Self {
        Self {
            workspace_id,
            target,
            expires_at_unix_ms,
        }
    }

    fn allows(
        &self,
        workspace_id: &WorkspaceId,
        target: &ProviderTargetV1,
        now_unix_ms: u64,
    ) -> Result<(), HttpTransportError> {
        if self.workspace_id != *workspace_id || self.target != *target {
            return Err(HttpTransportError::EgressDenied);
        }
        if now_unix_ms >= self.expires_at_unix_ms {
            return Err(HttpTransportError::EgressExpired {
                expires_at_unix_ms: self.expires_at_unix_ms,
            });
        }
        Ok(())
    }
}

pub trait CredentialBroker: Send {
    fn lease(&mut self, target: &ProviderTargetV1) -> Option<CredentialLease>;
}

pub struct CredentialLease {
    target: ProviderTargetV1,
    value: Vec<u8>,
}

impl CredentialLease {
    pub fn new(target: &ProviderTargetV1, mut value: Vec<u8>) -> Result<Self, HttpTransportError> {
        if value.is_empty()
            || value.len() > MAX_CREDENTIAL_BYTES
            || !value.iter().all(|byte| matches!(byte, 0x21..=0x7e))
        {
            value.fill(0);
            return Err(HttpTransportError::InvalidCredential);
        }
        Ok(Self {
            target: target.clone(),
            value,
        })
    }

    fn expose(&self) -> &str {
        std::str::from_utf8(&self.value)
            .expect("CredentialLease construction guarantees visible ASCII")
    }
}

impl Drop for CredentialLease {
    fn drop(&mut self) {
        self.value.fill(0);
    }
}

#[derive(Default)]
struct ProviderTransportCancellationState {
    cancelled: AtomicBool,
    socket: SocketCancellation,
}

#[derive(Clone, Default)]
pub struct ProviderTransportCancellation(Arc<ProviderTransportCancellationState>);

impl ProviderTransportCancellation {
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
        self.0.socket.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn reset(&self) {
        self.0.cancelled.store(false, Ordering::Release);
        self.0.socket.reset();
    }

    fn socket_cancellation(&self) -> SocketCancellation {
        self.0.socket.clone()
    }
}

impl fmt::Debug for ProviderTransportCancellation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderTransportCancellation")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

pub(crate) struct NativeHttpsExchange {
    request_lease: Option<CredentialLease>,
    status: Option<u16>,
    retry_after_utc: Option<String>,
    retry_advice: Option<ProviderRetryAdvice>,
    body_code: Option<&'static str>,
    chunks: Vec<Vec<u8>>,
    transport_end: NativeTransportEnd,
    diagnostic_event_type: Option<&'static str>,
}

impl NativeHttpsExchange {
    #[cfg(test)]
    pub(crate) fn normalize_for_request(
        self,
        adapter: &dyn NativeProviderAdapter,
        request: &ProviderRequest,
        attempt_id: &ModelAttemptId,
    ) -> Vec<ProviderEvent> {
        self.normalize(attempt_id, false, |chunks, transport_end| {
            adapter.normalize_for_request(request, attempt_id, chunks, transport_end)
        })
    }

    pub(crate) fn normalize_for_encoded_request(
        mut self,
        adapter: &dyn NativeProviderAdapter,
        request: &ProviderRequest,
        encoded: &EncodedProviderRequest,
        target: &ProviderTargetV1,
        attempt_id: &ModelAttemptId,
    ) -> Vec<ProviderEvent> {
        let loopback_denied = matches!(self.status, Some(401 | 403))
            && validate_provider_endpoint(target) == Ok(ProviderEndpointPolicy::LoopbackHttp);
        let lease = self.request_lease.take();
        let mut events = self.normalize(attempt_id, loopback_denied, |chunks, transport_end| {
            adapter.normalize_for_encoded_request(
                request,
                encoded,
                target,
                attempt_id,
                chunks,
                transport_end,
            )
        });
        if let Some(ProviderEvent::Terminal { terminal, .. }) = events.last_mut() {
            let reported = terminal.models().and_then(|models| models.reported());
            let echoes_private_data = reported.is_some_and(|model| {
                let path = target.endpoint().base_path().trim_end_matches('/');
                // A requested model such as org/v1-small is already public in
                // this report. Its namespace can overlap the endpoint path.
                (model != target.model() && !path.is_empty() && model.as_str().contains(path))
                    || lease
                        .as_ref()
                        .is_some_and(|key| model.as_str().contains(key.expose()))
            });
            if terminal.models().is_none() || echoes_private_data {
                *terminal =
                    terminal
                        .clone()
                        .with_models(codepursuit_core::ProviderRequestModels::new(
                            target.model().clone(),
                            None,
                        ));
            }
        }
        events
    }

    fn normalize(
        self,
        attempt_id: &ModelAttemptId,
        loopback_denied: bool,
        normalize: impl FnOnce(&[Vec<u8>], NativeTransportEnd) -> Vec<ProviderEvent>,
    ) -> Vec<ProviderEvent> {
        let Self {
            request_lease: _,
            status,
            retry_after_utc,
            retry_advice,
            body_code,
            chunks,
            transport_end,
            diagnostic_event_type,
        } = self;
        let http_terminal = if transport_end == NativeTransportEnd::LocalAbort {
            None
        } else {
            status.and_then(|status| {
                let retry_advice = if transport_end == NativeTransportEnd::CleanEof {
                    retry_advice
                } else {
                    None
                };
                if loopback_denied {
                    let error = SafeProviderError::new(
                        ProviderFailureClass::Authentication,
                        "loopback_access_denied",
                        loopback_denial_message(status),
                    )
                    .expect("static loopback access denial is bounded");
                    return Some(ProviderTerminal::failed(error));
                }
                terminal_for_http_status(
                    status,
                    retry_after_utc.as_deref(),
                    body_code,
                    retry_advice,
                )
            })
        };
        if let Some(terminal) = http_terminal {
            return vec![
                ProviderEvent::TransportEnded {
                    attempt_id: attempt_id.clone(),
                },
                ProviderEvent::Terminal {
                    attempt_id: attempt_id.clone(),
                    terminal,
                },
            ];
        }
        let mut events = normalize(&chunks, transport_end);
        if transport_end == NativeTransportEnd::IoError
            && let Some(event_type) = diagnostic_event_type
        {
            let diagnostic =
                ProviderDiagnostic::new(event_type, ProviderDiagnosticDisposition::Informational)
                    .expect("static HTTPS diagnostic code is valid");
            events.insert(
                0,
                ProviderEvent::DiagnosticObserved {
                    attempt_id: attempt_id.clone(),
                    diagnostic,
                },
            );
        }
        events
    }
}

fn loopback_denial_message(status: u16) -> String {
    format!("The local service denied access (HTTP {status}). Loopback HTTP sends no credentials.")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderEndpointPolicy {
    Https,
    LoopbackHttp,
}

/// Validate the exact endpoint policy supported by the Provider transport.
///
/// HTTPS keeps the existing Provider behavior. Plain HTTP is accepted only for
/// a Custom Chat Completions target whose origin contains a standard loopback
/// IP literal.
pub fn validate_provider_endpoint(
    target: &ProviderTargetV1,
) -> Result<ProviderEndpointPolicy, HttpTransportError> {
    canonical_target_parts(target).map(|(_, _, policy)| policy)
}

#[derive(Debug)]
struct ProviderResolver<R>(R);

impl<R: Resolver> Resolver for ProviderResolver<R> {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, UreqError> {
        // DefaultResolver forwards system lookup failures as ordinary I/O errors.
        // Preserve their origin here, before socket reads and writes can fail the same way.
        let failure = match self.0.resolve(uri, config, timeout) {
            Err(UreqError::Timeout(ureq::Timeout::Resolve)) => {
                HttpTransportError::DnsResolutionTimeout
            }
            Err(UreqError::Io(error)) if error.kind() == io::ErrorKind::TimedOut => {
                HttpTransportError::DnsResolutionTimeout
            }
            Err(UreqError::HostNotFound | UreqError::Io(_)) => {
                HttpTransportError::DnsResolutionFailed
            }
            result => return result,
        };
        Err(UreqError::Other(Box::new(failure)))
    }
}

pub struct HttpTransport {
    agent: ureq::Agent,
    cancellation: ProviderTransportCancellation,
    policy: ProviderEndpointPolicy,
    #[cfg(test)]
    fake: Option<Box<dyn Fn(FakeHttpsRequest) -> RawHttpsResponse + Send + Sync>>,
}

impl HttpTransport {
    pub fn new(target: &ProviderTargetV1) -> Result<Self, HttpTransportError> {
        let policy = validate_provider_endpoint(target)?;
        Ok(Self::with_policy(policy))
    }

    fn with_policy(policy: ProviderEndpointPolicy) -> Self {
        let cancellation = ProviderTransportCancellation::default();
        let idle_timeout = match policy {
            ProviderEndpointPolicy::Https => HTTPS_IDLE_TIMEOUT,
            ProviderEndpointPolicy::LoopbackHttp => LOOPBACK_HTTP_IDLE_TIMEOUT,
        };
        let connector = ()
            .chain(AbortableTcpConnector::new(
                cancellation.socket_cancellation(),
                idle_timeout,
            ))
            .chain(RustlsConnector::default());
        Self::with_parts(policy, cancellation, connector, DefaultResolver::default())
    }

    fn with_parts(
        policy: ProviderEndpointPolicy,
        cancellation: ProviderTransportCancellation,
        connector: impl Connector,
        resolver: impl Resolver,
    ) -> Self {
        let config = ureq::Agent::config_builder()
            .https_only(policy == ProviderEndpointPolicy::Https)
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_resolve(Some(HTTPS_RESOLVE_TIMEOUT))
            .timeout_connect(Some(HTTPS_CONNECT_TIMEOUT))
            .build();
        Self {
            agent: ureq::Agent::with_parts(config, connector, ProviderResolver(resolver)),
            cancellation,
            policy,
            #[cfg(test)]
            fake: None,
        }
    }

    fn require_policy(&self, target: &ProviderTargetV1) -> Result<(), HttpTransportError> {
        let observed = validate_provider_endpoint(target)?;
        if observed != self.policy {
            return Err(HttpTransportError::InvalidEndpointTarget);
        }
        Ok(())
    }

    fn require_model_scope(
        &self,
        workspace_id: &WorkspaceId,
        target: &ProviderTargetV1,
        grant: &WorkspaceEgressGrant,
        now_unix_ms: u64,
    ) -> Result<(), HttpTransportError> {
        self.require_policy(target)?;
        grant.allows(workspace_id, target, now_unix_ms)
    }

    pub(crate) fn check_successor_request_ready(
        &self,
        workspace_id: &WorkspaceId,
        target: &ProviderTargetV1,
        grant: &WorkspaceEgressGrant,
        broker: &mut dyn CredentialBroker,
        now_unix_ms: u64,
    ) -> Result<(), HttpTransportError> {
        self.require_model_scope(workspace_id, target, grant, now_unix_ms)?;
        let endpoint = endpoint(target)?;
        let _lease = lease_for_endpoint(&endpoint, target, broker)?;
        Ok(())
    }

    #[cfg(test)]
    fn for_test() -> Self {
        Self::with_policy(ProviderEndpointPolicy::Https)
    }

    #[cfg(test)]
    fn new_for_local_http_test() -> Self {
        Self::with_policy(ProviderEndpointPolicy::LoopbackHttp)
    }

    pub(crate) fn cancellation(&self) -> ProviderTransportCancellation {
        self.cancellation.clone()
    }

    /// Fetch the models exposed by the exact Provider target and egress grant.
    ///
    /// Model discovery is deliberately separate from request encoding: the GET
    /// requests carry no source, compiled context, or request body. The
    /// Provider's native response is reduced to the small public model shape by
    /// `model_discovery` and never appears in an error or diagnostic.
    pub(crate) fn list_models(
        &self,
        workspace_id: &WorkspaceId,
        target: &ProviderTargetV1,
        grant: &WorkspaceEgressGrant,
        broker: &mut dyn CredentialBroker,
        mut now_unix_ms: impl FnMut() -> Result<u64, HttpTransportError>,
    ) -> Result<Vec<AvailableModel>, HttpTransportError> {
        self.require_policy(target)?;
        let protocol = protocol_for(target)?;
        let endpoint = models_endpoint(target, protocol)?;

        let mut models = Vec::new();
        let mut next_cursor = None;
        let mut previous_lease: Option<CredentialLease> = None;
        let mut seen_cursors = std::collections::HashSet::new();
        let mut total_response_bytes = 0usize;
        let check_cancelled = || {
            if self.cancellation.is_cancelled() {
                return Err(HttpTransportError::ModelDiscoveryCancelled);
            }
            Ok(())
        };
        let mut before_send = || {
            check_cancelled()?;
            grant.allows(workspace_id, target, now_unix_ms()?)?;
            check_cancelled()
        };
        loop {
            before_send()?;
            let lease = lease_for_endpoint(&endpoint, target, broker)?;
            // A cursor and its metadata belong to the account that obtained them.
            if let Some(previous) = previous_lease.take()
                && lease.as_ref().map(CredentialLease::expose) != Some(previous.expose())
            {
                return Err(HttpTransportError::ModelDiscoveryCredentialChanged);
            }
            let prepared = prepare_model_list_request(
                target,
                &endpoint,
                protocol,
                next_cursor.as_deref(),
                lease.as_ref().map(CredentialLease::expose),
            );
            let response = self.send_model_list_request(prepared, &mut before_send)?;
            let exchange = finish_response(response)?;
            if exchange.transport_end != NativeTransportEnd::CleanEof {
                return Err(match exchange.transport_end {
                    NativeTransportEnd::LocalAbort => HttpTransportError::ModelDiscoveryCancelled,
                    NativeTransportEnd::Pending | NativeTransportEnd::IoError => {
                        HttpTransportError::ModelDiscoveryTransport
                    }
                    NativeTransportEnd::CleanEof => unreachable!(),
                });
            }
            match exchange.status {
                Some(200) => {}
                Some(status) => {
                    return Err(HttpTransportError::ModelDiscoveryHttpStatus {
                        status,
                        policy: self.policy,
                        retry_after_utc: exchange.retry_after_utc,
                    });
                }
                None => return Err(HttpTransportError::ModelDiscoveryTransport),
            }

            let page_bytes = exchange.chunks.iter().map(Vec::len).sum::<usize>();
            if page_bytes > MAX_NATIVE_EXCHANGE_BYTES
                || total_response_bytes > MAX_NATIVE_EXCHANGE_BYTES - page_bytes
            {
                return Err(HttpTransportError::ResponseTooLarge);
            }
            total_response_bytes += page_bytes;
            let body: Vec<u8> = exchange.chunks.into_iter().flatten().collect();
            let ModelListPage {
                models: page_models,
                next_cursor: page_cursor,
            } = parse_page(protocol, &body)?;
            if let Some(secret) = lease.as_ref().map(CredentialLease::expose)
                && (page_models.iter().any(|model| {
                    model.id.contains(secret)
                        || model
                            .effort_tokens
                            .iter()
                            .any(|token| token.contains(secret))
                        || model
                            .name
                            .as_deref()
                            .is_some_and(|name| name.contains(secret))
                }) || page_cursor
                    .as_deref()
                    .is_some_and(|cursor| cursor.contains(secret)))
            {
                return Err(HttpTransportError::InvalidModelListResponse);
            }
            models.extend(page_models);
            let Some(cursor) = page_cursor else {
                break;
            };
            if !seen_cursors.insert(cursor.clone()) {
                return Err(HttpTransportError::InvalidModelListResponse);
            }
            next_cursor = Some(cursor);
            previous_lease = lease;
        }
        Ok(models)
    }

    pub(crate) fn exchange(
        &self,
        workspace_id: &WorkspaceId,
        target: &ProviderTargetV1,
        grant: &WorkspaceEgressGrant,
        request: &EncodedProviderRequest,
        broker: &mut dyn CredentialBroker,
        now_unix_ms: impl FnMut() -> Result<u64, HttpTransportError>,
    ) -> Result<NativeHttpsExchange, HttpTransportError> {
        let mut ignore_chunks = |_: &[Vec<u8>]| {};
        self.exchange_with_chunks(
            workspace_id,
            target,
            grant,
            request,
            broker,
            now_unix_ms,
            &mut ignore_chunks,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn exchange_with_chunks(
        &self,
        workspace_id: &WorkspaceId,
        target: &ProviderTargetV1,
        grant: &WorkspaceEgressGrant,
        request: &EncodedProviderRequest,
        broker: &mut dyn CredentialBroker,
        mut now_unix_ms: impl FnMut() -> Result<u64, HttpTransportError>,
        chunks_received: &mut dyn FnMut(&[Vec<u8>]),
    ) -> Result<NativeHttpsExchange, HttpTransportError> {
        self.require_model_scope(workspace_id, target, grant, now_unix_ms()?)?;
        if request.body().len() > MAX_NATIVE_REQUEST_BYTES {
            return Err(HttpTransportError::RequestTooLarge);
        }
        let endpoint = endpoint(target)?;
        if self.cancellation.is_cancelled() {
            return Err(HttpTransportError::CancelledBeforeDispatch);
        }
        let lease = lease_for_endpoint(&endpoint, target, broker)?;
        let prepared = prepare_request(
            target,
            endpoint,
            request.body(),
            lease.as_ref().map(CredentialLease::expose),
        );
        grant.allows(workspace_id, target, now_unix_ms()?)?;
        if self.cancellation.is_cancelled() {
            return Err(HttpTransportError::CancelledBeforeDispatch);
        }

        #[cfg(test)]
        let response = if let Some(fake) = self.fake.as_ref() {
            let response = fake(FakeHttpsRequest::from(prepared));
            let live_size = response
                .chunks
                .iter()
                .try_fold(0usize, |total, chunk| total.checked_add(chunk.len()));
            if live_size.is_some_and(|total| total <= MAX_NATIVE_EXCHANGE_BYTES)
                && response.status.is_some_and(|status| {
                    !(300..400).contains(&status) && terminal_for_status(status).is_none()
                })
            {
                for count in 1..=response.chunks.len() {
                    chunks_received(&response.chunks[..count]);
                }
            }
            response
        } else {
            self.send_with_chunks(prepared, Some(target), chunks_received)?
        };
        #[cfg(not(test))]
        let response = self.send_with_chunks(prepared, Some(target), chunks_received)?;

        let mut exchange = finish_response(response)?;
        exchange.request_lease = lease;
        Ok(exchange)
    }

    #[cfg(test)]
    fn send(
        &self,
        prepared: PreparedRequest<'_>,
        target: Option<&ProviderTargetV1>,
    ) -> RawHttpsResponse {
        let mut ignore_chunks = |_: &[Vec<u8>]| {};
        self.send_with_chunks(prepared, target, &mut ignore_chunks)
            .expect("loopback fixture uses an IP literal")
    }

    fn send_model_list_request(
        &self,
        prepared: PreparedGetRequest,
        before_send: &mut dyn FnMut() -> Result<(), HttpTransportError>,
    ) -> Result<RawHttpsResponse, HttpTransportError> {
        #[cfg(test)]
        if let Some(fake) = self.fake.as_ref() {
            let request = FakeHttpsRequest::from(prepared);
            before_send()?;
            return Ok(fake(request));
        }
        let mut request = self.agent.get(&prepared.url);
        for (name, value) in &prepared.headers {
            request = request.header(*name, value.as_str());
        }
        for (name, value) in &prepared.query {
            request = request.query(*name, value.as_str());
        }
        let mut ignore_chunks = |_: &[Vec<u8>]| {};
        before_send()?;
        Ok(self.read_response(request.call(), None, &mut ignore_chunks))
    }

    fn send_with_chunks(
        &self,
        prepared: PreparedRequest<'_>,
        target: Option<&ProviderTargetV1>,
        chunks_received: &mut dyn FnMut(&[Vec<u8>]),
    ) -> Result<RawHttpsResponse, HttpTransportError> {
        let mut request = self.agent.post(&prepared.url);
        for (name, value) in &prepared.headers {
            request = request.header(*name, value.as_str());
        }
        for (name, value) in &prepared.query {
            request = request.query(*name, value.as_str());
        }
        let response = request.send(prepared.body);
        // With redirects and proxies disabled, resolution precedes the first HTTP write.
        if let Err(UreqError::Other(source)) = &response
            && let Some(error) = source.downcast_ref::<HttpTransportError>()
            && matches!(
                error,
                HttpTransportError::DnsResolutionFailed | HttpTransportError::DnsResolutionTimeout
            )
            && !self.cancellation.is_cancelled()
        {
            return Err(error.clone());
        }
        Ok(self.read_response(response, target, chunks_received))
    }

    fn read_response(
        &self,
        response: Result<ureq::http::Response<ureq::Body>, UreqError>,
        target: Option<&ProviderTargetV1>,
        chunks_received: &mut dyn FnMut(&[Vec<u8>]),
    ) -> RawHttpsResponse {
        let mut response = match response {
            Ok(response) => response,
            Err(error) => {
                let cancelled = self.cancellation.is_cancelled();
                return RawHttpsResponse {
                    status: None,
                    retry_after_utc: None,
                    retry_advice: None,
                    body_code: None,
                    chunks: Vec::new(),
                    transport_end: if cancelled {
                        NativeTransportEnd::LocalAbort
                    } else {
                        NativeTransportEnd::IoError
                    },
                    diagnostic_event_type: (!cancelled).then(|| diagnostic_for_ureq_error(&error)),
                };
            }
        };
        let status = response.status().as_u16();
        let status_received_at = Instant::now();
        if (300..400).contains(&status) {
            return RawHttpsResponse {
                status: Some(status),
                retry_after_utc: None,
                retry_advice: None,
                body_code: None,
                chunks: Vec::new(),
                transport_end: NativeTransportEnd::CleanEof,
                diagnostic_event_type: None,
            };
        }
        if terminal_for_status(status).is_some() {
            let retry_after = normalized_retry_after(response.headers(), SystemTime::now());
            let retry_after_utc = retry_after
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .map(|deadline| deadline.utc.clone());
            let retry_allowed = header_allows_retry(response.headers());
            let mut limit = None;
            let mut transport_end = NativeTransportEnd::CleanEof;
            let mut body_code = None;
            if let Some(classifier) = target.and_then(|target| limit_error_code(target, status)) {
                let (body, local_abort) = {
                    let mut reader = response.body_mut().as_reader();
                    read_bounded_limit_error_body(
                        &mut reader,
                        &self.cancellation,
                        status_received_at + HTTP_ERROR_BODY_DEADLINE,
                    )
                };
                drop(response);
                if local_abort || self.cancellation.is_cancelled() {
                    transport_end = NativeTransportEnd::LocalAbort;
                } else if let Some(body) = body
                    && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body)
                {
                    let code = classifier(&value["error"]);
                    if status == 429 {
                        limit = limit_class(code);
                        if limit == Some(ProviderFailureClass::QuotaOrBilling) {
                            body_code = Some("insufficient_quota");
                        }
                    } else {
                        body_code = request_limit(code).map(|(code, _)| code);
                    }
                }
            }
            let retry_advice = if retry_allowed && !self.cancellation.is_cancelled() {
                match (status, limit, retry_after) {
                    (503, _, Ok(None)) => Some(ProviderRetryAdvice::new(None)),
                    (503, _, Ok(Some(deadline)))
                    | (429, Some(ProviderFailureClass::RateLimit), Ok(Some(deadline))) => {
                        Some(ProviderRetryAdvice::new(Some(deadline.not_before_unix_ms)))
                    }
                    _ => None,
                }
            } else {
                None
            };
            return RawHttpsResponse {
                status: Some(status),
                retry_after_utc,
                retry_advice,
                body_code,
                chunks: Vec::new(),
                transport_end,
                diagnostic_event_type: None,
            };
        }

        let mut chunks = Vec::new();
        let mut total = 0usize;
        let mut cadence = LiveChunkCadence::new(Instant::now());
        let mut diagnostic_event_type = None;
        let transport_end = if self.cancellation.is_cancelled() {
            NativeTransportEnd::LocalAbort
        } else {
            let mut reader = response.body_mut().as_reader();
            thread::scope(|scope| {
                let (sender, receiver) = mpsc::sync_channel(1);
                let worker = match thread::Builder::new().spawn_scoped(scope, move || {
                    let mut buffer = [0_u8; RESPONSE_CHUNK_BYTES];
                    let mut read_total = 0usize;
                    loop {
                        let (message, finished) = match reader.read(&mut buffer) {
                            Ok(0) => (ResponseRead::End(Ok(())), true),
                            Ok(read) => {
                                read_total += read;
                                (
                                    ResponseRead::Chunk(buffer[..read].to_vec()),
                                    read_total > MAX_NATIVE_EXCHANGE_BYTES,
                                )
                            }
                            Err(error) => (ResponseRead::End(Err(error)), true),
                        };
                        if sender.send(message).is_err() || finished {
                            break;
                        }
                    }
                }) {
                    Ok(worker) => worker,
                    Err(error) => {
                        diagnostic_event_type = Some(diagnostic_for_response_read_error(&error));
                        return NativeTransportEnd::IoError;
                    }
                };
                let mut guard = ResponseReaderGuard {
                    receiver: Some(receiver),
                    socket: self.cancellation.socket_cancellation(),
                };
                let mut end = loop {
                    let receiver = guard.receiver.as_ref().unwrap();
                    let received = if total > cadence.reported_bytes {
                        let deadline = cadence.last_reported_at + LIVE_CHUNK_MAX_DELAY;
                        receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    } else {
                        receiver
                            .recv()
                            .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                    };
                    match received {
                        Ok(ResponseRead::Chunk(chunk)) => {
                            total += chunk.len();
                            chunks.push(chunk);
                            if total > MAX_NATIVE_EXCHANGE_BYTES {
                                break NativeTransportEnd::CleanEof;
                            }
                            if cadence.take_due(total, Instant::now()) {
                                chunks_received(&chunks);
                            }
                        }
                        Ok(ResponseRead::End(result)) => {
                            if self.cancellation.is_cancelled() {
                                break NativeTransportEnd::LocalAbort;
                            }
                            match result {
                                Ok(()) => break NativeTransportEnd::CleanEof,
                                Err(error) => {
                                    diagnostic_event_type =
                                        Some(diagnostic_for_response_read_error(&error));
                                    break NativeTransportEnd::IoError;
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if cadence.take_due(total, Instant::now()) {
                                chunks_received(&chunks);
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            if self.cancellation.is_cancelled() {
                                break NativeTransportEnd::LocalAbort;
                            }
                            diagnostic_event_type = Some(DIAGNOSTIC_RESPONSE_READ_FAILED);
                            break NativeTransportEnd::IoError;
                        }
                    }
                };
                if cadence.take_tail(total) {
                    chunks_received(&chunks);
                }
                if worker.join().is_err() && !self.cancellation.is_cancelled() {
                    diagnostic_event_type = Some(DIAGNOSTIC_RESPONSE_READ_FAILED);
                    end = NativeTransportEnd::IoError;
                }
                drop(guard.receiver.take());
                end
            })
        };
        RawHttpsResponse {
            status: Some(status),
            retry_after_utc: None,
            retry_advice: None,
            body_code: None,
            chunks,
            transport_end,
            diagnostic_event_type,
        }
    }

    #[cfg(test)]
    fn with_fake(
        fake: impl Fn(FakeHttpsRequest) -> RawHttpsResponse + Send + Sync + 'static,
    ) -> Self {
        let mut transport = Self::for_test();
        transport.fake = Some(Box::new(fake));
        transport
    }
}

fn read_bounded_limit_error_body(
    reader: &mut impl Read,
    cancellation: &ProviderTransportCancellation,
    deadline: Instant,
) -> (Option<Vec<u8>>, bool) {
    let (finished_tx, finished_rx) = mpsc::channel();
    let socket_cancellation = cancellation.socket_cancellation();
    let timer = thread::Builder::new()
        .name("codepursuit-http-error-body-deadline".to_owned())
        .spawn(move || {
            if matches!(
                finished_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                socket_cancellation.cancel();
            }
        });
    let Ok(timer) = timer else {
        return (None, cancellation.is_cancelled());
    };

    let mut body = Vec::with_capacity(MAX_HTTP_ERROR_BODY_BYTES.min(RESPONSE_CHUNK_BYTES));
    let mut buffer = [0_u8; RESPONSE_CHUNK_BYTES];
    let mut completed_before_deadline = false;
    let mut local_abort = false;
    loop {
        if cancellation.is_cancelled() {
            local_abort = true;
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        let remaining = MAX_HTTP_ERROR_BODY_BYTES + 1 - body.len();
        let read_limit = remaining.min(buffer.len());
        match reader.read(&mut buffer[..read_limit]) {
            Ok(0) => {
                completed_before_deadline = Instant::now() < deadline;
                break;
            }
            Ok(read) => {
                body.extend_from_slice(&buffer[..read]);
                if body.len() > MAX_HTTP_ERROR_BODY_BYTES {
                    break;
                }
            }
            Err(_) => {
                local_abort = cancellation.is_cancelled();
                break;
            }
        }
    }
    let _ = finished_tx.send(());
    timer
        .join()
        .expect("HTTP error-body deadline worker must not panic");
    if cancellation.is_cancelled() {
        return (None, true);
    }
    if local_abort || !completed_before_deadline || body.len() > MAX_HTTP_ERROR_BODY_BYTES {
        return (None, false);
    }
    (Some(body), false)
}

struct PreparedRequest<'a> {
    url: String,
    headers: Vec<(&'static str, String)>,
    query: Vec<(&'static str, String)>,
    body: &'a [u8],
}

struct PreparedGetRequest {
    url: String,
    headers: Vec<(&'static str, String)>,
    query: Vec<(&'static str, String)>,
}

#[derive(Clone, Copy)]
enum AuthStyle {
    None,
    Bearer,
    Anthropic,
    Gemini,
}

struct Endpoint {
    url: String,
    auth: AuthStyle,
}

fn lease_for_endpoint(
    endpoint: &Endpoint,
    target: &ProviderTargetV1,
    broker: &mut dyn CredentialBroker,
) -> Result<Option<CredentialLease>, HttpTransportError> {
    let lease = if matches!(endpoint.auth, AuthStyle::None) {
        None
    } else {
        Some(
            broker
                .lease(target)
                .ok_or(HttpTransportError::CredentialUnavailable)?,
        )
    };
    if lease.as_ref().is_some_and(|lease| lease.target != *target) {
        return Err(HttpTransportError::CredentialTargetMismatch);
    }
    Ok(lease)
}

fn models_endpoint(
    target: &ProviderTargetV1,
    protocol: ModelListProtocol,
) -> Result<Endpoint, HttpTransportError> {
    let (origin, base, policy) = canonical_target_parts(target)?;
    let auth = if policy == ProviderEndpointPolicy::LoopbackHttp {
        AuthStyle::None
    } else {
        match protocol {
            ModelListProtocol::OpenAiCompatible | ModelListProtocol::KimiOpenAiCompatible => {
                AuthStyle::Bearer
            }
            ModelListProtocol::Anthropic => {
                if ureq::http::HeaderValue::try_from(target.api_surface().revision()).is_err() {
                    return Err(HttpTransportError::InvalidEndpointTarget);
                }
                AuthStyle::Anthropic
            }
            ModelListProtocol::Gemini => AuthStyle::Gemini,
        }
    };
    Ok(Endpoint {
        url: format!("{origin}{base}/models"),
        auth,
    })
}

fn canonical_target_parts(
    target: &ProviderTargetV1,
) -> Result<(String, String, ProviderEndpointPolicy), HttpTransportError> {
    let raw_origin = target.endpoint().origin();
    if raw_origin.contains(['?', '#']) {
        return Err(HttpTransportError::InvalidEndpointTarget);
    }
    let parsed_origin: ureq::http::Uri = raw_origin
        .parse()
        .map_err(|_| HttpTransportError::InvalidEndpointTarget)?;
    let authority = parsed_origin
        .authority()
        .ok_or(HttpTransportError::InvalidEndpointTarget)?;
    if authority.as_str().contains('@') || parsed_origin.path() != "/" {
        return Err(HttpTransportError::InvalidEndpointTarget);
    }
    validate_explicit_authority_port(authority)?;
    let policy = match parsed_origin.scheme_str() {
        Some("https") => ProviderEndpointPolicy::Https,
        Some("http") => {
            if target.provider_kind().as_str() != "custom"
                || target.api_surface().name() != "chat_completions"
            {
                return Err(HttpTransportError::InvalidEndpointTarget);
            }
            let authority_host = authority.host();
            let (host, bracketed) = if let Some(host) = authority_host.strip_prefix('[') {
                (
                    host.strip_suffix(']')
                        .ok_or(HttpTransportError::InvalidEndpointTarget)?,
                    true,
                )
            } else if authority_host.ends_with(']') {
                return Err(HttpTransportError::InvalidEndpointTarget);
            } else {
                (authority_host, false)
            };
            let address: IpAddr = host
                .parse()
                .map_err(|_| HttpTransportError::InvalidEndpointTarget)?;
            let is_loopback_literal = match (address, bracketed) {
                (IpAddr::V4(address), false) => address.is_loopback(),
                (IpAddr::V6(address), true) => address == Ipv6Addr::LOCALHOST,
                _ => false,
            };
            if !is_loopback_literal {
                return Err(HttpTransportError::InvalidEndpointTarget);
            }
            ProviderEndpointPolicy::LoopbackHttp
        }
        _ => return Err(HttpTransportError::InvalidEndpointTarget),
    };
    let base = target.endpoint().base_path();
    if !base.starts_with('/')
        || base.contains(['?', '#'])
        || base
            .split('/')
            .any(|component| matches!(component, "." | ".."))
    {
        return Err(HttpTransportError::InvalidEndpointTarget);
    }
    let origin = raw_origin.trim_end_matches('/').to_owned();
    let base = if base == "/" {
        String::new()
    } else {
        base.trim_end_matches('/').to_owned()
    };
    Ok((origin, base, policy))
}

fn validate_explicit_authority_port(
    authority: &ureq::http::uri::Authority,
) -> Result<(), HttpTransportError> {
    let raw_authority = authority.as_str();
    let host = authority.host();
    let suffix = raw_authority
        .strip_prefix(host)
        .ok_or(HttpTransportError::InvalidEndpointTarget)?;
    if suffix.is_empty() {
        return Ok(());
    }
    let port = suffix
        .strip_prefix(':')
        .ok_or(HttpTransportError::InvalidEndpointTarget)?;
    if port.is_empty()
        || !port.bytes().all(|byte| byte.is_ascii_digit())
        || port.parse::<u16>().is_err()
    {
        return Err(HttpTransportError::InvalidEndpointTarget);
    }
    Ok(())
}

fn endpoint(target: &ProviderTargetV1) -> Result<Endpoint, HttpTransportError> {
    let (origin, base, policy) = canonical_target_parts(target)?;

    let (suffix, mut auth) = match (target.provider_kind().as_str(), target.api_surface().name()) {
        ("openai" | "deepseek", "responses") => ("/responses".to_owned(), AuthStyle::Bearer),
        ("anthropic", "messages") => {
            if ureq::http::HeaderValue::try_from(target.api_surface().revision()).is_err() {
                return Err(HttpTransportError::InvalidEndpointTarget);
            }
            ("/messages".to_owned(), AuthStyle::Anthropic)
        }
        ("gemini", "generate_content") => {
            let model = target.model().as_str();
            let model = model.strip_prefix("models/").unwrap_or(model);
            if model.is_empty() {
                return Err(HttpTransportError::InvalidEndpointTarget);
            }
            if !model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            {
                return Err(HttpTransportError::InvalidEndpointTarget);
            }
            (
                format!("/models/{model}:streamGenerateContent"),
                AuthStyle::Gemini,
            )
        }
        ("deepseek" | "zai" | "kimi" | "custom", "chat_completions") => {
            ("/chat/completions".to_owned(), AuthStyle::Bearer)
        }
        _ => return Err(HttpTransportError::UnsupportedSurface),
    };
    if policy == ProviderEndpointPolicy::LoopbackHttp {
        auth = AuthStyle::None;
    }
    Ok(Endpoint {
        url: format!("{origin}{base}{suffix}"),
        auth,
    })
}

fn prepare_request<'a>(
    target: &ProviderTargetV1,
    endpoint: Endpoint,
    body: &'a [u8],
    credential: Option<&str>,
) -> PreparedRequest<'a> {
    let mut headers = vec![
        ("content-type", "application/json".to_owned()),
        ("accept", "text/event-stream".to_owned()),
    ];
    let mut query = Vec::new();
    match endpoint.auth {
        AuthStyle::None => {}
        AuthStyle::Bearer => {
            let credential = credential.expect("authenticated endpoint has a credential lease");
            headers.push(("authorization", format!("Bearer {credential}")));
        }
        AuthStyle::Anthropic => {
            let credential = credential.expect("authenticated endpoint has a credential lease");
            headers.push(("x-api-key", credential.to_owned()));
            headers.push((
                "anthropic-version",
                target.api_surface().revision().to_owned(),
            ));
            // This beta is observation-only when the request omits `thinking`;
            // explicit Anthropic modes use it for the server-side binding
            // policy carried in the request body.
            headers.push((
                "anthropic-beta",
                "thinking-binding-controls-2026-08-01".to_owned(),
            ));
        }
        AuthStyle::Gemini => {
            let credential = credential.expect("authenticated endpoint has a credential lease");
            headers.push(("x-goog-api-key", credential.to_owned()));
            query.push(("alt", "sse".to_owned()));
        }
    }
    PreparedRequest {
        url: endpoint.url,
        headers,
        query,
        body,
    }
}

fn prepare_model_list_request(
    target: &ProviderTargetV1,
    endpoint: &Endpoint,
    protocol: ModelListProtocol,
    cursor: Option<&str>,
    credential: Option<&str>,
) -> PreparedGetRequest {
    let mut headers = vec![("accept", "application/json".to_owned())];
    match endpoint.auth {
        AuthStyle::None => {}
        AuthStyle::Bearer => {
            let credential = credential.expect("authenticated endpoint has a credential lease");
            headers.push(("authorization", format!("Bearer {credential}")));
        }
        AuthStyle::Anthropic => {
            let credential = credential.expect("authenticated endpoint has a credential lease");
            headers.push(("x-api-key", credential.to_owned()));
            headers.push((
                "anthropic-version",
                target.api_surface().revision().to_owned(),
            ));
        }
        AuthStyle::Gemini => {
            let credential = credential.expect("authenticated endpoint has a credential lease");
            headers.push(("x-goog-api-key", credential.to_owned()));
        }
    }

    let mut query = Vec::new();
    match protocol {
        ModelListProtocol::OpenAiCompatible | ModelListProtocol::KimiOpenAiCompatible => {}
        ModelListProtocol::Anthropic => {
            query.push(("limit", "1000".to_owned()));
            if let Some(cursor) = cursor {
                query.push(("after_id", cursor.to_owned()));
            }
        }
        ModelListProtocol::Gemini => {
            query.push(("pageSize", "1000".to_owned()));
            if let Some(cursor) = cursor {
                query.push(("pageToken", cursor.to_owned()));
            }
        }
    }
    PreparedGetRequest {
        url: endpoint.url.clone(),
        headers,
        query,
    }
}

struct RawHttpsResponse {
    status: Option<u16>,
    retry_after_utc: Option<String>,
    retry_advice: Option<ProviderRetryAdvice>,
    body_code: Option<&'static str>,
    chunks: Vec<Vec<u8>>,
    transport_end: NativeTransportEnd,
    diagnostic_event_type: Option<&'static str>,
}

fn diagnostic_for_ureq_error(error: &UreqError) -> &'static str {
    match error {
        UreqError::HostNotFound => DIAGNOSTIC_DNS_RESOLUTION_FAILED,
        UreqError::Timeout(ureq::Timeout::Resolve) => DIAGNOSTIC_DNS_RESOLUTION_TIMEOUT,
        UreqError::Timeout(ureq::Timeout::Connect) => DIAGNOSTIC_CONNECTION_TIMEOUT,
        UreqError::Timeout(_) => DIAGNOSTIC_REQUEST_TIMEOUT,
        UreqError::Tls(_) | UreqError::Rustls(_) => DIAGNOSTIC_TLS_FAILED,
        UreqError::Io(error) => match error.kind() {
            io::ErrorKind::TimedOut => DIAGNOSTIC_REQUEST_TIMEOUT,
            io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::AddrNotAvailable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown => DIAGNOSTIC_CONNECTION_FAILED,
            _ => DIAGNOSTIC_TRANSPORT_FAILED,
        },
        UreqError::ConnectionFailed => DIAGNOSTIC_CONNECTION_FAILED,
        _ => DIAGNOSTIC_TRANSPORT_FAILED,
    }
}

fn diagnostic_for_response_read_error(error: &io::Error) -> &'static str {
    if let Some(source) = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<UreqError>())
    {
        return match source {
            UreqError::Timeout(_) => DIAGNOSTIC_RESPONSE_READ_TIMEOUT,
            UreqError::Tls(_) | UreqError::Rustls(_) => DIAGNOSTIC_TLS_FAILED,
            UreqError::HostNotFound => DIAGNOSTIC_DNS_RESOLUTION_FAILED,
            UreqError::Io(source) if source.kind() == io::ErrorKind::TimedOut => {
                DIAGNOSTIC_RESPONSE_READ_TIMEOUT
            }
            UreqError::Io(_) => DIAGNOSTIC_RESPONSE_READ_FAILED,
            _ => DIAGNOSTIC_RESPONSE_READ_FAILED,
        };
    }
    match error.kind() {
        io::ErrorKind::TimedOut => DIAGNOSTIC_RESPONSE_READ_TIMEOUT,
        _ => DIAGNOSTIC_RESPONSE_READ_FAILED,
    }
}

fn finish_response(response: RawHttpsResponse) -> Result<NativeHttpsExchange, HttpTransportError> {
    if response
        .status
        .is_some_and(|status| (300..400).contains(&status))
    {
        return Err(HttpTransportError::RedirectRejected);
    }
    if response
        .status
        .is_some_and(|status| terminal_for_status(status).is_some())
    {
        return Ok(NativeHttpsExchange {
            request_lease: None,
            status: response.status,
            retry_after_utc: response.retry_after_utc,
            retry_advice: response.retry_advice,
            body_code: response.body_code,
            chunks: Vec::new(),
            transport_end: response.transport_end,
            diagnostic_event_type: None,
        });
    }
    let mut total = 0usize;
    for chunk in &response.chunks {
        total = total
            .checked_add(chunk.len())
            .ok_or(HttpTransportError::ResponseTooLarge)?;
        if total > MAX_NATIVE_EXCHANGE_BYTES {
            return Err(HttpTransportError::ResponseTooLarge);
        }
    }
    Ok(NativeHttpsExchange {
        request_lease: None,
        status: response.status,
        retry_after_utc: response.retry_after_utc,
        retry_advice: response.retry_advice,
        body_code: response.body_code,
        chunks: response.chunks,
        transport_end: response.transport_end,
        diagnostic_event_type: response.diagnostic_event_type,
    })
}

#[cfg(test)]
struct FakeHttpsRequest {
    method: &'static str,
    url: String,
    headers: Vec<(&'static str, String)>,
    query: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

#[cfg(test)]
impl From<PreparedRequest<'_>> for FakeHttpsRequest {
    fn from(request: PreparedRequest<'_>) -> Self {
        Self {
            method: "POST",
            url: request.url,
            headers: request.headers,
            query: request.query,
            body: request.body.to_vec(),
        }
    }
}

#[cfg(test)]
impl From<PreparedGetRequest> for FakeHttpsRequest {
    fn from(request: PreparedGetRequest) -> Self {
        Self {
            method: "GET",
            url: request.url,
            headers: request.headers,
            query: request.query,
            body: Vec::new(),
        }
    }
}

fn terminal_for_status(status: u16) -> Option<ProviderTerminal> {
    match status {
        401 | 403 => Some(classified_failure("authentication_error")),
        402 => Some(classified_failure("insufficient_quota")),
        408 => Some(classified_failure("transport_error")),
        413 => Some(classified_failure("request_too_large")),
        429 => Some(classified_failure("rate_limit")),
        400..=499 => Some(classified_failure("invalid_request")),
        503 => Some(classified_failure("service_unavailable")),
        500..=599 => Some(classified_failure("provider_error")),
        _ => None,
    }
}

fn limit_error_code(target: &ProviderTargetV1, status: u16) -> Option<LimitErrorCode> {
    match (
        status,
        target.provider_kind().as_str(),
        target.api_surface().name(),
    ) {
        (400 | 429, "anthropic", "messages") => Some(anthropic_error_code),
        (400, "gemini", "generate_content") => Some(|error| {
            if crate::common::gemini_input_overflow(error) {
                "context_length_exceeded"
            } else {
                "invalid_request"
            }
        }),
        (400, _, "responses" | "chat_completions")
        | (429, "openai" | "deepseek", "responses")
        | (429, "custom", "chat_completions") => Some(openai_error_code),
        _ => None,
    }
}

fn http_status_message(
    status: u16,
    retry_after_utc: Option<&str>,
    body_code: Option<&'static str>,
) -> Option<String> {
    let message = match status {
        401 => "Provider authentication was rejected (HTTP 401). Check the configured credentials.",
        403 => {
            "Provider access was denied (HTTP 403). Check permission for the configured resource."
        }
        402 => "Provider quota or billing blocked the request (HTTP 402).",
        408 => "Provider request timed out (HTTP 408).",
        400 => body_code
            .and_then(request_limit)
            .map_or("Provider rejected the request", |(_, message)| message),
        413 => "Provider rejected the request because its payload is too large",
        429 if body_code == Some("insufficient_quota") => {
            "Provider billing, credits, usage, or spend limits blocked the request (HTTP 429). Check account billing, remaining credits, and configured usage or spend limits."
        }
        429 => "Provider reported an HTTP 429 request limit.",
        404..=499 => "Provider rejected the request",
        503 => "Provider service is unavailable (HTTP 503).",
        500..=599 => "Provider reported an HTTP server error",
        _ => return None,
    };
    let message = match status {
        400..=499 if !matches!(status, 401 | 402 | 403 | 408 | 429) => {
            format!("{message} (HTTP {status}).")
        }
        500..=599 if status != 503 => format!("{message} (HTTP {status})."),
        _ => message.to_owned(),
    };
    let message = if let Some(retry_after_utc) = retry_after_utc {
        format!(
            "{message} The service's Retry-After time, rounded up to the second, is {retry_after_utc}."
        )
    } else {
        message
    };
    Some(message)
}

fn terminal_for_http_status(
    status: u16,
    retry_after_utc: Option<&str>,
    body_code: Option<&'static str>,
    retry_advice: Option<ProviderRetryAdvice>,
) -> Option<ProviderTerminal> {
    let base = if let Some(code) = body_code {
        classified_failure(code)
    } else {
        terminal_for_status(status)?
    };
    let (class, code) = match base.cause() {
        Some(ProviderTerminalCause::Failure(error)) => (error.class(), error.code()),
        _ => unreachable!("HTTP status failures have a classified failure cause"),
    };
    let message = http_status_message(status, retry_after_utc, body_code)?;
    let mut error = SafeProviderError::new(class, code, message)
        .expect("HTTP failure status and normalized Retry-After produce bounded safe text");
    if let Some(advice) = retry_advice {
        error = error.with_retry_advice(advice);
    }
    Some(ProviderTerminal::failed(error))
}

fn normalized_retry_after(
    headers: &ureq::http::HeaderMap,
    now: SystemTime,
) -> Result<Option<NormalizedRetryAfter>, ()> {
    let mut values = headers.get_all(ureq::http::header::RETRY_AFTER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    parse_retry_after(value.to_str().map_err(|_| ())?, now).map(Some)
}

fn header_allows_retry(headers: &ureq::http::HeaderMap) -> bool {
    let mut values = headers.get_all("x-should-retry").iter();
    let Some(value) = values.next() else {
        return true;
    };
    values.next().is_none()
        && value
            .to_str()
            .is_ok_and(|value| value.trim_matches([' ', '\t']).eq_ignore_ascii_case("true"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpTransportError {
    InvalidEndpointTarget,
    UnsupportedSurface,
    SystemTimeBeforeUnixEpoch,
    SystemTimeOutOfRange,
    EgressDenied,
    EgressExpired {
        expires_at_unix_ms: u64,
    },
    CancelledBeforeDispatch,
    CredentialUnavailable,
    CredentialTargetMismatch,
    InvalidCredential,
    RequestTooLarge,
    DnsResolutionFailed,
    DnsResolutionTimeout,
    ResponseTooLarge,
    RedirectRejected,
    InvalidModelListResponse,
    ModelDiscoveryHttpStatus {
        status: u16,
        policy: ProviderEndpointPolicy,
        retry_after_utc: Option<String>,
    },
    ModelDiscoveryTransport,
    ModelDiscoveryCancelled,
    ModelDiscoveryCredentialChanged,
}

impl fmt::Display for HttpTransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidEndpointTarget => "Provider target is not a canonical supported endpoint",
            Self::UnsupportedSurface => "Provider API surface is unsupported",
            Self::SystemTimeBeforeUnixEpoch => "system time is before the Unix epoch",
            Self::SystemTimeOutOfRange => "system time exceeds the Provider grant clock",
            Self::EgressDenied => "Workspace egress grant does not cover this Provider request",
            Self::EgressExpired { expires_at_unix_ms } => {
                return write!(
                    formatter,
                    "Workspace egress grant expired at Unix time {expires_at_unix_ms} ms"
                );
            }
            Self::CancelledBeforeDispatch => "Provider request was cancelled before dispatch",
            Self::CredentialUnavailable => "Provider credential is unavailable",
            Self::CredentialTargetMismatch => "Provider credential lease does not match the target",
            Self::InvalidCredential => "Provider credential is invalid",
            Self::RequestTooLarge => "Provider request exceeds its byte bound",
            Self::DnsResolutionFailed => {
                "Provider DNS resolution failed. Check the endpoint hostname and DNS settings."
            }
            Self::DnsResolutionTimeout => {
                "Provider DNS resolution timed out. Check the network and DNS settings."
            }
            Self::ResponseTooLarge => "Provider response exceeds its byte bound",
            Self::RedirectRejected => "Provider redirect was rejected",
            Self::InvalidModelListResponse => "Provider model discovery response is malformed",
            Self::ModelDiscoveryHttpStatus {
                status,
                policy,
                retry_after_utc,
            } => {
                if *policy == ProviderEndpointPolicy::LoopbackHttp && matches!(status, 401 | 403) {
                    return write!(
                        formatter,
                        "{} Check whether the local service accepts anonymous requests.",
                        loopback_denial_message(*status)
                    );
                }
                let message = http_status_message(*status, retry_after_utc.as_deref(), None)
                    .unwrap_or_else(|| {
                        format!("Provider model discovery returned HTTP status {status}")
                    });
                return formatter.write_str(&message);
            }
            Self::ModelDiscoveryTransport => "Provider model discovery transport failed",
            Self::ModelDiscoveryCancelled => "Provider model discovery was cancelled",
            Self::ModelDiscoveryCredentialChanged => {
                "The Provider credential changed during model discovery. Request the model list again."
            }
        };
        formatter.write_str(message)
    }
}

impl Error for HttpTransportError {}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;
