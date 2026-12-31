use super::*;
use crate::request::{EncodedProviderRequest, sealed::NativeProviderRequestEncoder};
use crate::{
    AnthropicMessagesAdapter, AnthropicPromptCache, ChatCompletionsAdapter, ChatCompletionsDialect,
    GeminiGenerateContentAdapter, HttpProviderPort, NativeProviderAdapter, OpenAiResponsesAdapter,
    ProviderToolDefinition,
};
use codepursuit_core::{
    AccountProfileIdentity, ContextCompiler, ProviderApiSurfaceV1, ProviderEndpointV1,
    ProviderFailureClass, ProviderKind, ProviderModelIdentity, ProviderPort, ProviderRequest,
    ProviderServiceTier, ProviderSpeed, ProviderTerminalCause, ProviderTransportOptionsFingerprint,
    RuntimePortErrorKind, SemanticLedgerEntry, ToolProposal, TurnInputSource,
};
use codepursuit_protocol::{ContextEpoch, ProviderLiveSignal, ToolCallId, TurnId};
use serde_json::json;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

const NOW: u64 = 50_000;
const SECRET_CANARY: &str = "placeholder-provider-secret-canary";
const ERROR_HEADER_CANARY: &str = "provider-error-header-canary";
const FIXED_RETRY_AFTER: &str = "Wed, 21 Oct 2015 07:28:00 GMT";
static MODEL_DISCOVERY_ERROR_GET_COUNT: AtomicUsize = AtomicUsize::new(0);

fn target(
    kind: &str,
    surface: &str,
    origin: &str,
    base_path: &str,
    model: &str,
    fingerprint: &str,
) -> ProviderTargetV1 {
    ProviderTargetV1::new(
        ProviderKind::new(kind).unwrap(),
        ProviderEndpointV1::new(origin, base_path, fingerprint).unwrap(),
        AccountProfileIdentity::profile(format!("{kind}-profile")).unwrap(),
        ProviderApiSurfaceV1::new(surface, "fixture-v1").unwrap(),
        ProviderModelIdentity::new(model).unwrap(),
        ProviderTransportOptionsFingerprint::new("transport-v1").unwrap(),
    )
}

#[test]
fn endpoint_policy_accepts_https_and_only_custom_loopback_http_literals() {
    let https = target(
        "custom",
        "chat_completions",
        "https://api.example.test",
        "/v1",
        "fixture-model",
        "https-custom",
    );
    assert_eq!(
        validate_provider_endpoint(&https),
        Ok(ProviderEndpointPolicy::Https)
    );
    assert!(HttpTransport::new(&https).is_ok());

    for origin in [
        "http://127.0.0.1:11434",
        "http://127.255.10.20:1234",
        "http://[::1]:11434",
    ] {
        let local = target(
            "custom",
            "chat_completions",
            origin,
            "/v1",
            "fixture-model",
            "local-origin",
        );
        assert_eq!(
            validate_provider_endpoint(&local),
            Ok(ProviderEndpointPolicy::LoopbackHttp),
            "accepted loopback origin: {origin}"
        );
        assert!(HttpTransport::new(&local).is_ok());
    }

    for origin in [
        "http://localhost:11434",
        "http://codepursuit.local:11434",
        "http://192.168.1.4:11434",
        "http://8.8.8.8:11434",
        "http://0.0.0.0:11434",
        "http://2130706433:11434",
        "http://0177.0.0.1:11434",
        "http://[127.0.0.1]:11434",
        "http://[::ffff:127.0.0.1]:11434",
        "http://127.0.0.1:65536",
        "http://127.0.0.1:abc",
        "http://127.0.0.1:",
        "http://[::1]:65536",
        "http://user@127.0.0.1:11434",
        "http://127.0.0.1:11434?token=x",
        "http://127.0.0.1:11434#fragment",
        "http://127.0.0.1:11434/v1",
    ] {
        let invalid = target(
            "custom",
            "chat_completions",
            origin,
            "/v1",
            "fixture-model",
            "invalid-origin",
        );
        assert!(
            matches!(
                validate_provider_endpoint(&invalid),
                Err(HttpTransportError::InvalidEndpointTarget)
            ),
            "rejected origin: {origin}"
        );
        assert!(HttpTransport::new(&invalid).is_err());
    }

    for origin in [
        "https://api.example.test:65536",
        "https://api.example.test:abc",
        "https://api.example.test:",
        "https://[::1]:65536",
    ] {
        let invalid = target(
            "custom",
            "chat_completions",
            origin,
            "/v1",
            "fixture-model",
            "invalid-explicit-https-port",
        );
        assert!(
            matches!(
                validate_provider_endpoint(&invalid),
                Err(HttpTransportError::InvalidEndpointTarget)
            ),
            "rejected malformed explicit HTTPS port: {origin}"
        );
    }

    for (kind, surface) in [("openai", "responses"), ("custom", "responses")] {
        let invalid = target(
            kind,
            surface,
            "http://127.0.0.1:11434",
            "/v1",
            "fixture-model",
            "invalid-http-target",
        );
        assert!(validate_provider_endpoint(&invalid).is_err());
    }
}

struct CountingEmptyBroker(Arc<AtomicUsize>);

impl CredentialBroker for CountingEmptyBroker {
    fn lease(&mut self, _target: &ProviderTargetV1) -> Option<CredentialLease> {
        self.0.fetch_add(1, Ordering::SeqCst);
        None
    }
}

fn read_local_http_request(socket: &mut TcpStream) -> (String, Vec<u8>) {
    let mut header_bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while !header_bytes.ends_with(b"\r\n\r\n") {
        socket.read_exact(&mut byte).unwrap();
        header_bytes.push(byte[0]);
        assert!(
            header_bytes.len() <= 16 * 1024,
            "request headers are bounded"
        );
    }
    let headers = String::from_utf8(header_bytes).unwrap();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    let mut body = vec![0; content_length];
    socket.read_exact(&mut body).unwrap();
    (headers, body)
}

fn write_local_http_response(
    socket: &mut TcpStream,
    status: u16,
    reason: &str,
    extra_headers: &str,
    body: &[u8],
) {
    write!(
        socket,
        "HTTP/1.1 {status} {reason}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .unwrap();
    socket.write_all(body).unwrap();
    socket.flush().unwrap();
}

#[test]
fn production_loopback_transport_uses_get_and_post_without_credentials() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let target = target(
        "custom",
        "chat_completions",
        &format!("http://{address}"),
        "/v1",
        "fixture-model",
        "local-test-service",
    );
    let workspace_id = WorkspaceId::new("workspace-loopback-http").unwrap();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), NOW + 1);
    let transport = HttpTransport::new(&target).unwrap();
    let adapter =
        ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::Custom).unwrap();
    let broker_calls = Arc::new(AtomicUsize::new(0));
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let (headers, body) = read_local_http_request(&mut socket);
        let request_line = headers.lines().next().unwrap();
        assert_eq!(request_line, "GET /v1/models HTTP/1.1");
        assert!(body.is_empty());
        let lower_headers = headers.to_ascii_lowercase();
        assert!(!lower_headers.contains("authorization:"));
        assert!(!lower_headers.contains("x-api-key:"));
        assert!(!request_line.contains('?'));
        write_local_http_response(
            &mut socket,
            200,
            "OK",
            "Content-Type: application/json\r\n",
            br#"{"object":"list","data":[{"id":"fixture-model"}]}"#,
        );
        drop(socket);

        let (mut socket, _) = listener.accept().unwrap();
        let (headers, body) = read_local_http_request(&mut socket);
        let request_line = headers.lines().next().unwrap();
        assert_eq!(request_line, "POST /v1/chat/completions HTTP/1.1");
        assert!(!body.is_empty());
        let lower_headers = headers.to_ascii_lowercase();
        assert!(!lower_headers.contains("authorization:"));
        assert!(!lower_headers.contains("x-api-key:"));
        assert!(!request_line.contains('?'));
        let stream = concat!(
            "data: {\"id\":\"local-response\",\"model\":\"fixture-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"local-ready\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"local-response\",\"model\":\"fixture-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        write_local_http_response(
            &mut socket,
            200,
            "OK",
            "Content-Type: text/event-stream\r\n",
            stream.as_bytes(),
        );
    });

    let mut broker = CountingEmptyBroker(broker_calls.clone());
    let models = transport
        .list_models(&workspace_id, &target, &grant, &mut broker, || Ok(NOW))
        .unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "fixture-model");
    assert_eq!(broker_calls.load(Ordering::SeqCst), 0);

    let request = empty_start_request("loopback-provider-request");
    let encoded = adapter.encode_request(&request, None).unwrap();
    let exchange = transport
        .exchange(
            &workspace_id,
            &target,
            &grant,
            &encoded,
            &mut broker,
            || Ok(NOW),
        )
        .unwrap();
    let events = exchange.normalize_for_request(
        &adapter,
        &request,
        &ModelAttemptId::new("loopback-provider-request").unwrap(),
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(format!("{events:?}").contains("local-ready"));
    assert_eq!(broker_calls.load(Ordering::SeqCst), 0);
    server.join().unwrap();
}

#[test]
fn production_loopback_wait_can_be_cancelled_without_resending_the_request() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let target = target(
        "custom",
        "chat_completions",
        &format!("http://{address}"),
        "/v1",
        "fixture-model",
        "local-cancel-service",
    );
    let workspace_id = WorkspaceId::new("workspace-loopback-cancel").unwrap();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), NOW + 1);
    let adapter =
        ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::Custom).unwrap();
    let request = empty_start_request("loopback-cancelled-request");
    let encoded = adapter.encode_request(&request, None).unwrap();
    let transport = HttpTransport::new(&target).unwrap();
    let cancellation = transport.cancellation();
    let (request_seen_tx, request_seen_rx) = mpsc::sync_channel(0);
    let (release_server_tx, release_server_rx) = mpsc::sync_channel(0);
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let (headers, body) = read_local_http_request(&mut socket);
        assert_eq!(
            headers.lines().next().unwrap(),
            "POST /v1/chat/completions HTTP/1.1"
        );
        assert!(!body.is_empty());
        request_seen_tx.send(()).unwrap();

        // Hold the connection without response headers while the local service
        // processes a long prompt, until the test releases it after cancellation.
        let _ = release_server_rx.recv_timeout(Duration::from_secs(3));
        drop(socket);

        listener.set_nonblocking(true).unwrap();
        assert!(matches!(
            listener.accept(),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock
        ));
    });

    let (exchange_tx, exchange_rx) = mpsc::sync_channel(0);
    let client = thread::spawn(move || {
        let mut broker = CountingEmptyBroker(Arc::new(AtomicUsize::new(0)));
        let result = transport.exchange(
            &workspace_id,
            &target,
            &grant,
            &encoded,
            &mut broker,
            || Ok(NOW),
        );
        exchange_tx.send(result).unwrap();
    });

    request_seen_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("the production transport sent its local request");
    let cancellation_started = Instant::now();
    cancellation.cancel();
    let exchange = exchange_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("cancellation should promptly release the blocked socket")
        .unwrap();
    assert!(cancellation_started.elapsed() < Duration::from_secs(1));
    let events = exchange.normalize_for_request(
        &adapter,
        &request,
        &ModelAttemptId::new("loopback-cancelled-request").unwrap(),
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );
    assert_eq!(
        terminal(&events).cause(),
        Some(&ProviderTerminalCause::LocalTransportAbort)
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::DiagnosticObserved { .. }))
    );
    release_server_tx.send(()).unwrap();
    server.join().unwrap();
    client.join().unwrap();
}

#[test]
fn production_live_publishes_complete_small_sse_before_cancel() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let target = target(
        "custom",
        "chat_completions",
        &format!("http://{address}"),
        "/v1",
        "fixture-model",
        "live-small-tail",
    );
    let workspace_id = WorkspaceId::new("workspace-live-small-tail").unwrap();
    let adapter =
        ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::Custom).unwrap();
    let transport = HttpTransport::new(&target).unwrap();
    let cancellation = transport.cancellation();
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(adapter),
        transport,
        WorkspaceEgressGrant::new(workspace_id, target, u64::MAX),
        Box::new(CountingEmptyBroker(Arc::new(AtomicUsize::new(0)))),
    );
    let (flushed_tx, flushed_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let (headers, _) = read_local_http_request(&mut socket);
        assert_eq!(
            headers.lines().next().unwrap(),
            "POST /v1/chat/completions HTTP/1.1"
        );
        let sse = concat!(
            "data: {\"id\":\"tail-response\",\"model\":\"fixture-model\",",
            "\"choices\":[{\"index\":0,\"delta\":{\"content\":\"small-tail\"},",
            "\"finish_reason\":null}]}\n\n"
        );
        assert!(sse.len() < LIVE_CHUNK_BATCH_BYTES);
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n", sse.len(), sse).unwrap();
        socket.flush().unwrap();
        flushed_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(4));
    });
    let (live_tx, live_rx) = mpsc::channel();
    let watchdog = thread::spawn(move || {
        let flushed = flushed_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let started = Instant::now();
        let before_cancel = flushed && live_rx.recv_timeout(Duration::from_millis(1500)).is_ok();
        let elapsed = started.elapsed();
        cancellation.cancel();
        let _ = release_tx.send(());
        (flushed, before_cancel, elapsed)
    });

    let caller = thread::current().id();
    let snapshots = Rc::new(RefCell::new(Vec::new()));
    let recorded = Rc::clone(&snapshots);
    let events = port.send_with_live(empty_start_request("live-small-tail"), &mut |signal| {
        if signal.assistant_text == "small-tail" {
            let _ = live_tx.send(());
        }
        recorded.borrow_mut().push((thread::current().id(), signal));
    });
    let (flushed, before_cancel, elapsed) = watchdog.join().unwrap();
    server.join().unwrap();
    let events = events.unwrap();
    eprintln!(
        "small SSE: flushed={flushed}, live_before_cancel={before_cancel}, elapsed={elapsed:?}"
    );
    assert!(flushed, "server did not flush the SSE");
    assert!(
        before_cancel,
        "small complete SSE was not live before cancellation"
    );
    assert!(snapshots.borrow().iter().all(|(id, _)| *id == caller));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );
    assert_eq!(
        terminal(&events).cause(),
        Some(&ProviderTerminalCause::LocalTransportAbort)
    );
    assert!(format!("{events:?}").contains("small-tail"));
}

#[test]
fn production_https_live_publishes_small_sse_before_cancel() {
    use std::cell::RefCell;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::rc::Rc;

    struct Peer(Child);
    impl Drop for Peer {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }

    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/live_tail_tls.py"
    );
    let mut peer = Peer(
        Command::new("python3")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = peer.0.stdin.take().unwrap();
    let mut output = BufReader::new(peer.0.stdout.take().unwrap());
    let mut ready = String::new();
    output.read_line(&mut ready).unwrap();
    let ready: serde_json::Value = serde_json::from_str(&ready).unwrap();
    let certificate =
        ureq::tls::Certificate::from_pem(ready["certificate"].as_str().unwrap().as_bytes())
            .unwrap();
    let target = target(
        "custom",
        "chat_completions",
        &format!("https://127.0.0.1:{}", ready["port"].as_u64().unwrap()),
        "/v1",
        "fixture-model",
        "https-live-small-tail",
    );
    let cancellation = ProviderTransportCancellation::default();
    let tls_config = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::from([certificate]))
        .build();
    let config = ureq::Agent::config_builder()
        .https_only(true)
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_resolve(Some(HTTPS_RESOLVE_TIMEOUT))
        .timeout_connect(Some(HTTPS_CONNECT_TIMEOUT))
        .tls_config(tls_config)
        .build();
    let connector = ()
        .chain(AbortableTcpConnector::new(
            cancellation.socket_cancellation(),
            HTTPS_IDLE_TIMEOUT,
        ))
        .chain(RustlsConnector::default());
    let transport = HttpTransport {
        agent: ureq::Agent::with_parts(config, connector, DefaultResolver::default()),
        cancellation: cancellation.clone(),
        policy: ProviderEndpointPolicy::Https,
        fake: None,
    };
    let workspace_id = WorkspaceId::new("workspace-https-live-small-tail").unwrap();
    let adapter =
        ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::Custom).unwrap();
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(adapter),
        transport,
        WorkspaceEgressGrant::new(workspace_id, target.clone(), u64::MAX),
        Box::new(PlaceholderBroker::for_target(&target)),
    );
    let (flushed_tx, flushed_rx) = mpsc::channel();
    let peer_output = thread::spawn(move || {
        let mut line = String::new();
        let flushed = output.read_line(&mut line).is_ok()
            && serde_json::from_str::<serde_json::Value>(&line)
                .is_ok_and(|value| value["flushed"] == true);
        let _ = flushed_tx.send(flushed);
    });
    let (live_tx, live_rx) = mpsc::channel();
    let watchdog = thread::spawn(move || {
        let flushed = flushed_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or(false);
        let started = Instant::now();
        let before_cancel = flushed && live_rx.recv_timeout(Duration::from_millis(1500)).is_ok();
        let elapsed = started.elapsed();
        cancellation.cancel();
        let _ = writeln!(input, "release");
        (flushed, before_cancel, elapsed)
    });
    let caller = thread::current().id();
    let snapshots = Rc::new(RefCell::new(Vec::new()));
    let recorded = Rc::clone(&snapshots);
    let events = port.send_with_live(
        empty_start_request("https-live-small-tail"),
        &mut |signal| {
            if signal.assistant_text == "small-tail" {
                let _ = live_tx.send(());
            }
            recorded.borrow_mut().push((thread::current().id(), signal));
        },
    );
    let (flushed, before_cancel, elapsed) = watchdog.join().unwrap();
    drop(peer);
    peer_output.join().unwrap();
    let events = events.unwrap();
    eprintln!(
        "HTTPS small SSE: flushed={flushed}, live_before_cancel={before_cancel}, elapsed={elapsed:?}"
    );
    assert!(flushed, "TLS handshake and SSE response did not complete");
    assert!(
        before_cancel,
        "small HTTPS SSE was not live before cancellation"
    );
    assert!(snapshots.borrow().iter().all(|(id, _)| *id == caller));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );
    assert_eq!(
        terminal(&events).cause(),
        Some(&ProviderTerminalCause::LocalTransportAbort)
    );
    assert!(format!("{events:?}").contains("small-tail"));
}

#[test]
fn production_https_openai_service_tier_keeps_requested_and_actual_separate() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    struct Peer(Child);
    impl Drop for Peer {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }

    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/live_tail_tls.py"
    );
    let mut peer = Peer(
        Command::new("python3")
            .arg(script)
            .arg("responses-service-tier")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut output = BufReader::new(peer.0.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    let ready: serde_json::Value = serde_json::from_str(&line).unwrap();
    let certificate =
        ureq::tls::Certificate::from_pem(ready["certificate"].as_str().unwrap().as_bytes())
            .unwrap();
    let target = target(
        "openai",
        "responses",
        &format!("https://127.0.0.1:{}", ready["port"].as_u64().unwrap()),
        "/v1",
        "fixture-model",
        "https-openai-service-tier",
    );
    let cancellation = ProviderTransportCancellation::default();
    let tls_config = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::from([certificate]))
        .build();
    let config = ureq::Agent::config_builder()
        .https_only(true)
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_resolve(Some(HTTPS_RESOLVE_TIMEOUT))
        .timeout_connect(Some(HTTPS_CONNECT_TIMEOUT))
        .tls_config(tls_config)
        .build();
    let connector = ()
        .chain(AbortableTcpConnector::new(
            cancellation.socket_cancellation(),
            HTTPS_IDLE_TIMEOUT,
        ))
        .chain(RustlsConnector::default());
    let transport = HttpTransport {
        agent: ureq::Agent::with_parts(config, connector, DefaultResolver::default()),
        cancellation,
        policy: ProviderEndpointPolicy::Https,
        fake: None,
    };
    let workspace_id = WorkspaceId::new("workspace-https-openai-service-tier").unwrap();
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(OpenAiResponsesAdapter::new(target.clone()).unwrap()),
        transport,
        WorkspaceEgressGrant::new(workspace_id, target.clone(), u64::MAX),
        Box::new(PlaceholderBroker::for_target(&target)),
    );
    port.set_service_tier(Some(ProviderServiceTier::new("priority").unwrap()))
        .unwrap();
    let events = port
        .send(empty_start_request("https-openai-service-tier"))
        .unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    let received: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(received["request_ok"], true);
    assert!(peer.0.wait().unwrap().success());
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert_eq!(
        terminal(&events).service_tier().map(|tier| tier.as_str()),
        Some("default")
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::UsageObserved { .. }))
    );
}

#[test]
fn production_https_anthropic_speed_keeps_requested_and_actual_separate() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    struct Peer(Child);
    impl Drop for Peer {
        fn drop(&mut self) {
            if matches!(self.0.try_wait(), Ok(None)) {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }

    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/live_tail_tls.py"
    );
    let mut peer = Peer(
        Command::new("python3")
            .arg(script)
            .arg("messages-speed")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut output = BufReader::new(peer.0.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    let ready: serde_json::Value = serde_json::from_str(&line).unwrap();
    let certificate =
        ureq::tls::Certificate::from_pem(ready["certificate"].as_str().unwrap().as_bytes())
            .unwrap();
    let target = target(
        "anthropic",
        "messages",
        &format!("https://127.0.0.1:{}", ready["port"].as_u64().unwrap()),
        "/v1",
        "fixture-model",
        "https-anthropic-speed",
    );
    let cancellation = ProviderTransportCancellation::default();
    let tls_config = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::from([certificate]))
        .build();
    let config = ureq::Agent::config_builder()
        .https_only(true)
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_resolve(Some(HTTPS_RESOLVE_TIMEOUT))
        .timeout_connect(Some(HTTPS_CONNECT_TIMEOUT))
        .tls_config(tls_config)
        .build();
    let connector = ()
        .chain(AbortableTcpConnector::new(
            cancellation.socket_cancellation(),
            HTTPS_IDLE_TIMEOUT,
        ))
        .chain(RustlsConnector::default());
    let transport = HttpTransport {
        agent: ureq::Agent::with_parts(config, connector, DefaultResolver::default()),
        cancellation,
        policy: ProviderEndpointPolicy::Https,
        fake: None,
    };
    let workspace_id = WorkspaceId::new("workspace-https-anthropic-speed").unwrap();
    let (broker, credential_leases) = counting_broker(&target);
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(AnthropicMessagesAdapter::new(target.clone()).unwrap()),
        transport,
        WorkspaceEgressGrant::new(workspace_id, target, u64::MAX),
        Box::new(broker),
    );
    port.set_anthropic_speed(Some(ProviderSpeed::new("fast").unwrap()))
        .unwrap();
    let events = port
        .send(empty_start_request("https-anthropic-speed"))
        .unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    let received: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(received["request_ok"], true);
    assert_eq!(received["requests"], 1);
    assert_eq!(credential_leases.load(Ordering::Relaxed), 1);
    assert!(peer.0.wait().unwrap().success());
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert_eq!(
        terminal(&events).speed().map(ProviderSpeed::as_str),
        Some("standard")
    );
    let usage = events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::UsageObserved { usage, .. } => Some(usage),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.input_tokens(), Some(20));
    assert_eq!(usage.output_tokens(), Some(3));
    assert_eq!(usage.total_tokens(), Some(23));
}

#[test]
fn live_callback_panic_joins_reader_and_next_requests_keep_terminal_semantics() {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    fn accept_with_timeout(listener: &TcpListener) -> io::Result<TcpStream> {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            match listener.accept() {
                Ok((socket, _)) => return Ok(socket),
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => return Err(error),
            }
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let target = target(
        "custom",
        "chat_completions",
        &format!("http://{address}"),
        "/v1",
        "fixture-model",
        "live-panic-reuse",
    );
    let workspace_id = WorkspaceId::new("workspace-live-panic-reuse").unwrap();
    let transport = HttpTransport::new(&target).unwrap();
    let cancellation = transport.cancellation();
    let adapter =
        ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::Custom).unwrap();
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(adapter),
        transport,
        WorkspaceEgressGrant::new(workspace_id, target, u64::MAX),
        Box::new(CountingEmptyBroker(Arc::new(AtomicUsize::new(0)))),
    );
    let server = thread::spawn(move || -> io::Result<io::Result<usize>> {
        let mut first = accept_with_timeout(&listener)?;
        first.set_read_timeout(Some(Duration::from_secs(3)))?;
        read_local_http_request(&mut first);
        let first_sse = b"data: {\"id\":\"first\",\"model\":\"fixture-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"first\"},\"finish_reason\":null}]}\n\n";
        write!(
            first,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
            first_sse.len()
        )?;
        first.write_all(first_sse)?;
        first.write_all(b"\r\n")?;
        first.flush()?;
        let closed = first.read(&mut [0_u8; 1]);
        drop(first);

        let mut second = accept_with_timeout(&listener)?;
        read_local_http_request(&mut second);
        thread::sleep(Duration::from_millis(160));
        let no_terminal = b"data: {\"id\":\"second\",\"model\":\"fixture-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"second\"},\"finish_reason\":null}]}\n\n";
        write_local_http_response(
            &mut second,
            200,
            "OK",
            "Content-Type: text/event-stream\r\n",
            no_terminal,
        );
        drop(second);

        let mut third = accept_with_timeout(&listener)?;
        read_local_http_request(&mut third);
        let complete = concat!(
            "data: {\"id\":\"third\",\"model\":\"fixture-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"third\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"third\",\"model\":\"fixture-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        write_local_http_response(
            &mut third,
            200,
            "OK",
            "Content-Type: text/event-stream\r\n",
            complete.as_bytes(),
        );
        Ok(closed)
    });

    let (finished_tx, finished_rx) = mpsc::channel();
    let cancel_for_watchdog = cancellation.clone();
    let watchdog = thread::spawn(move || {
        let timely = finished_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        if !timely {
            cancel_for_watchdog.cancel();
        }
        timely
    });
    let first_calls = Rc::new(Cell::new(0));
    let calls = Rc::clone(&first_calls);
    let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        port.send_with_live(empty_start_request("panic-first"), &mut |_| {
            calls.set(calls.get() + 1);
            panic!("intentional live callback panic");
        })
    }));
    let _ = finished_tx.send(());
    let timely = watchdog.join().unwrap();
    let cancelled_after_panic = cancellation.is_cancelled();
    let later = Rc::new(RefCell::new(Vec::new()));
    let second_live = Rc::clone(&later);
    let second = port.send_with_live(empty_start_request("panic-second"), &mut |signal| {
        second_live.borrow_mut().push(signal.assistant_text);
    });
    let third_live = Rc::clone(&later);
    let third = port.send_with_live(empty_start_request("panic-third"), &mut |signal| {
        third_live.borrow_mut().push(signal.assistant_text);
    });
    let closed = server.join().unwrap().unwrap();

    assert!(timely, "callback unwind did not release the reader in time");
    assert!(first.is_err(), "the live callback did not unwind");
    assert!(
        !cancelled_after_panic,
        "internal cleanup changed user cancellation"
    );
    assert!(
        matches!(closed, Ok(0))
            || matches!(closed, Err(ref error) if error.kind() == io::ErrorKind::ConnectionReset)
    );
    assert_eq!(
        first_calls.get(),
        1,
        "an old callback ran after its request"
    );
    let second = second.unwrap();
    let third = third.unwrap();
    assert_eq!(
        terminal(&second).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );
    assert_eq!(
        terminal(&second).cause(),
        Some(&ProviderTerminalCause::AbnormalEof)
    );
    assert_eq!(
        terminal(&third).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    assert!(later.borrow().iter().all(|text| !text.contains("first")));
    assert!(format!("{second:?}").contains("second"));
    assert!(format!("{third:?}").contains("third"));
}

#[test]
fn production_loopback_redirect_is_rejected_without_a_second_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let target = target(
        "custom",
        "chat_completions",
        &format!("http://{address}"),
        "/v1",
        "fixture-model",
        "local-redirect-service",
    );
    let workspace_id = WorkspaceId::new("workspace-loopback-redirect").unwrap();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), NOW + 1);
    let transport = HttpTransport::new(&target).unwrap();
    let broker_calls = Arc::new(AtomicUsize::new(0));
    let second_connections = Arc::new(AtomicUsize::new(0));
    let server_second_connections = second_connections.clone();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let (headers, _) = read_local_http_request(&mut socket);
        assert_eq!(headers.lines().next().unwrap(), "GET /v1/models HTTP/1.1");
        write_local_http_response(
            &mut socket,
            302,
            "Found",
            "Location: /v1/redirected\r\n",
            b"",
        );
        drop(socket);
        listener.set_nonblocking(true).unwrap();
        for _ in 0..50 {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    server_second_connections.fetch_add(1, Ordering::SeqCst);
                    let _ = read_local_http_request(&mut socket);
                    write_local_http_response(&mut socket, 200, "OK", "", b"{}");
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("unexpected local accept error: {error}"),
            }
        }
    });

    let mut broker = CountingEmptyBroker(broker_calls.clone());
    assert!(matches!(
        transport.list_models(&workspace_id, &target, &grant, &mut broker, || Ok(NOW)),
        Err(HttpTransportError::RedirectRejected)
    ));
    assert_eq!(broker_calls.load(Ordering::SeqCst), 0);
    server.join().unwrap();
    assert_eq!(second_connections.load(Ordering::SeqCst), 0);
}

fn openai_target() -> ProviderTargetV1 {
    target(
        "openai",
        "responses",
        "https://openai.test",
        "/v1",
        "fixture-model",
        "openai-destination",
    )
}

fn deepseek_responses_target() -> ProviderTargetV1 {
    target(
        "deepseek",
        "responses",
        "https://deepseek.test",
        "/v1",
        "fixture-model",
        "deepseek-responses-error",
    )
}

fn gemini_target() -> ProviderTargetV1 {
    target(
        "gemini",
        "generate_content",
        "https://gemini.test",
        "/v1beta",
        "fixture-model",
        "gemini-destination",
    )
}

fn anthropic_target() -> ProviderTargetV1 {
    target(
        "anthropic",
        "messages",
        "https://anthropic.test",
        "/v1",
        "fixture-model",
        "anthropic-destination",
    )
}

fn encoded_request() -> EncodedProviderRequest {
    let request = empty_start_request("request-attempt");
    OpenAiResponsesAdapter::new(openai_target())
        .unwrap()
        .encode_request(&request, None)
        .unwrap()
}

fn terminal(events: &[ProviderEvent]) -> &codepursuit_core::ProviderTerminal {
    events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::Terminal { terminal, .. } => Some(terminal),
            _ => None,
        })
        .expect("normalized Provider events include a terminal")
}

fn empty_start_request(attempt_id: &str) -> ProviderRequest {
    ProviderRequest::Start {
        attempt_id: ModelAttemptId::new(attempt_id).unwrap(),
        context: ContextCompiler::default()
            .compile(ContextEpoch(1), &[])
            .unwrap(),
    }
}

fn history_goal_report_request() -> ProviderRequest {
    let prior_turn = TurnId::new("goal-report-prior-turn").unwrap();
    let report_call = ToolCallId::new("goal-report-prior-call").unwrap();
    let context = ContextCompiler::default()
        .compile(
            ContextEpoch(0),
            &[
                SemanticLedgerEntry::UserInputAccepted {
                    turn_id: prior_turn.clone(),
                    source: TurnInputSource::Goal,
                    input: "finish the requested task".to_owned(),
                    attachments: Vec::new(),
                },
                SemanticLedgerEntry::ToolProposalRejected {
                    turn_id: prior_turn,
                    attempt_id: ModelAttemptId::new("goal-report-prior-attempt").unwrap(),
                    tool_call_id: report_call.clone(),
                    proposal: ToolProposal::new(
                        report_call,
                        codepursuit_core::GOAL_REPORT_OPERATION,
                        r#"{"schema_version":1,"status":"complete","reason":"finished"}"#,
                    )
                    .unwrap(),
                    message: "prior Goal report was recorded".to_owned(),
                },
                SemanticLedgerEntry::UserInputAccepted {
                    turn_id: TurnId::new("goal-report-follow-up-turn").unwrap(),
                    source: TurnInputSource::User,
                    input: "please continue with a separate request".to_owned(),
                    attachments: Vec::new(),
                },
            ],
        )
        .unwrap();
    ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("goal-report-follow-up-attempt").unwrap(),
        context,
    }
}

fn encoded_request_with_tool_description(bytes: usize) -> EncodedProviderRequest {
    OpenAiResponsesAdapter::new(openai_target())
        .unwrap()
        .tools(vec![
            ProviderToolDefinition::new(
                "large_description",
                "x".repeat(bytes),
                json!({"type":"object"}),
            )
            .unwrap(),
        ])
        .encode_request(
            &ProviderRequest::Start {
                attempt_id: ModelAttemptId::new("large-request-attempt").unwrap(),
                context: ContextCompiler::default()
                    .compile(ContextEpoch(1), &[])
                    .unwrap(),
            },
            None,
        )
        .unwrap()
}

struct PlaceholderBroker {
    target: ProviderTargetV1,
    value: Option<Vec<u8>>,
}

impl PlaceholderBroker {
    fn for_target(target: &ProviderTargetV1) -> Self {
        Self {
            target: target.clone(),
            value: Some(SECRET_CANARY.as_bytes().to_vec()),
        }
    }
}

impl CredentialBroker for PlaceholderBroker {
    fn lease(&mut self, _target: &ProviderTargetV1) -> Option<CredentialLease> {
        CredentialLease::new(&self.target, self.value.take()?).ok()
    }
}

struct CountingBroker {
    target: ProviderTargetV1,
    calls: Arc<AtomicUsize>,
}

impl CredentialBroker for CountingBroker {
    fn lease(&mut self, _target: &ProviderTargetV1) -> Option<CredentialLease> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        CredentialLease::new(&self.target, SECRET_CANARY.as_bytes().to_vec()).ok()
    }
}

fn counting_broker(target: &ProviderTargetV1) -> (CountingBroker, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    (
        CountingBroker {
            target: target.clone(),
            calls: Arc::clone(&calls),
        },
        calls,
    )
}

fn header<'a>(request: &'a FakeHttpsRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find_map(|(observed, value)| (*observed == name).then_some(value.as_str()))
}

fn query<'a>(request: &'a FakeHttpsRequest, name: &str) -> Option<&'a str> {
    request
        .query
        .iter()
        .find_map(|(observed, value)| (*observed == name).then_some(value.as_str()))
}

fn fixed_request(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert_eq!(header(&request, "content-type"), Some("application/json"));
    assert_eq!(header(&request, "accept"), Some("text/event-stream"));
    assert!(!request.body.is_empty());

    match request.url.as_str() {
        "https://anthropic.test/v1/messages" => {
            assert_eq!(header(&request, "x-api-key"), Some(SECRET_CANARY));
            assert_eq!(header(&request, "anthropic-version"), Some("fixture-v1"));
            assert_eq!(
                header(&request, "anthropic-beta"),
                Some("thinking-binding-controls-2026-08-01")
            );
            assert!(header(&request, "authorization").is_none());
            assert!(request.query.is_empty());
        }
        "https://gemini.test/v1beta/models/gemini-2.5-flash:streamGenerateContent" => {
            assert_eq!(header(&request, "x-goog-api-key"), Some(SECRET_CANARY));
            assert_eq!(query(&request, "alt"), Some("sse"));
            assert!(header(&request, "authorization").is_none());
            assert!(query(&request, "key").is_none());
        }
        "https://openai.test/v1/responses"
        | "https://deepseek.test/responses"
        | "https://deepseek.test/chat/completions"
        | "https://zai.test/api/paas/v4/chat/completions"
        | "https://kimi.test/v1/chat/completions"
        | "https://custom.test/v1/chat/completions" => {
            assert_eq!(
                header(&request, "authorization"),
                Some("Bearer placeholder-provider-secret-canary")
            );
            assert!(request.query.is_empty());
        }
        unexpected => panic!("unexpected Provider URL: {unexpected}"),
    }

    raw_response(200, Vec::new())
}

fn gemini_resource_model_request(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert_eq!(
        request.url,
        "https://gemini.test/v1beta/models/gemini-2.5-flash:streamGenerateContent"
    );
    assert_eq!(header(&request, "x-goog-api-key"), Some(SECRET_CANARY));
    assert_eq!(query(&request, "alt"), Some("sse"));
    assert!(header(&request, "authorization").is_none());
    assert!(query(&request, "key").is_none());
    raw_response(200, Vec::new())
}

fn raw_response(status: u16, chunks: Vec<Vec<u8>>) -> RawHttpsResponse {
    RawHttpsResponse {
        status: Some(status),
        retry_after_utc: None,
        retry_advice: None,
        body_code: None,
        chunks,
        transport_end: NativeTransportEnd::CleanEof,
        diagnostic_event_type: None,
    }
}

fn openai_model_list(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert_eq!(request.method, "GET");
    assert_eq!(request.url, "https://openai.test/v1/models");
    assert_eq!(header(&request, "accept"), Some("application/json"));
    assert_eq!(
        header(&request, "authorization"),
        Some("Bearer placeholder-provider-secret-canary")
    );
    assert!(header(&request, "content-type").is_none());
    assert!(request.query.is_empty());
    assert!(request.body.is_empty());
    raw_response(
        200,
        vec![br#"{"object":"list","data":[{"id":"gpt-live"},{"id":"gpt-named","name":"GPT Named"}]}"#.to_vec()],
    )
}

fn kimi_model_list(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert_eq!(request.method, "GET");
    assert_eq!(request.url, "https://kimi.test/v1/models");
    assert_eq!(header(&request, "accept"), Some("application/json"));
    assert_eq!(
        header(&request, "authorization"),
        Some("Bearer placeholder-provider-secret-canary")
    );
    assert!(request.query.is_empty());
    assert!(request.body.is_empty());
    raw_response(
        200,
        vec![br#"{"data":[{"id":"kimi-k2","context_length":262144,"max_tokens":8192}]}"#.to_vec()],
    )
}

fn paginated_gemini_model_list(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert_eq!(request.method, "GET");
    assert_eq!(request.url, "https://gemini.test/v1beta/models");
    assert_eq!(header(&request, "accept"), Some("application/json"));
    assert_eq!(header(&request, "x-goog-api-key"), Some(SECRET_CANARY));
    assert_eq!(query(&request, "pageSize"), Some("1000"));
    assert!(query(&request, "key").is_none());
    assert!(request.body.is_empty());
    match query(&request, "pageToken") {
        None => raw_response(
            200,
            vec![br#"{"models":[{"name":"models/gemini-first","displayName":"Gemini First"}],"nextPageToken":"next"}"#.to_vec()],
        ),
        Some("next") => raw_response(
            200,
            vec![br#"{"models":[{"name":"models/gemini-second"}]}"#.to_vec()],
        ),
        Some(token) => panic!("unexpected model page token: {token}"),
    }
}

fn malformed_model_list(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert_eq!(request.method, "GET");
    assert!(request.body.is_empty());
    raw_response(
        200,
        vec![br#"{"object":"list","data":[{"id":3}]}"#.to_vec()],
    )
}

fn echoed_secret_model_list(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert_eq!(request.method, "GET");
    raw_response(
        200,
        vec![format!(r#"{{"object":"list","data":[{{"id":"{SECRET_CANARY}"}}]}}"#).into_bytes()],
    )
}

fn assert_model_discovery_error_get(request: FakeHttpsRequest) {
    let request_count = MODEL_DISCOVERY_ERROR_GET_COUNT.fetch_add(1, Ordering::SeqCst);
    assert_eq!(
        request_count, 0,
        "directory failure must stop after one GET"
    );
    assert_eq!(request.method, "GET");
    assert_eq!(request.url, "https://openai.test/v1/models");
    assert_eq!(header(&request, "accept"), Some("application/json"));
    assert_eq!(
        header(&request, "authorization"),
        Some("Bearer placeholder-provider-secret-canary")
    );
    assert!(request.query.is_empty());
    assert!(request.body.is_empty());
}

fn model_list_unauthorized(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert_model_discovery_error_get(request);
    raw_response(401, Vec::new())
}

fn model_list_forbidden(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert_model_discovery_error_get(request);
    raw_response(403, Vec::new())
}

fn model_list_rate_limited(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert_model_discovery_error_get(request);
    RawHttpsResponse {
        status: Some(429),
        retry_after_utc: Some("Wed, 21 Oct 2015 07:28:00 GMT".to_owned()),
        retry_advice: None,
        body_code: None,
        chunks: Vec::new(),
        transport_end: NativeTransportEnd::CleanEof,
        diagnostic_event_type: None,
    }
}

fn model_list_created(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert_model_discovery_error_get(request);
    raw_response(201, Vec::new())
}

#[test]
fn model_discovery_uses_a_scoped_get_and_returns_only_provider_models() {
    let workspace_id = WorkspaceId::new("workspace-model-discovery").unwrap();
    let target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), NOW + 1);
    let mut broker = PlaceholderBroker::for_target(&target);
    let models = HttpTransport::with_fake(openai_model_list)
        .list_models(&workspace_id, &target, &grant, &mut broker, || Ok(NOW))
        .unwrap();

    assert_eq!(
        models,
        vec![
            AvailableModel {
                id: "gpt-live".to_owned(),
                name: None,
                context_tokens: None,
                input_tokens: None,
                output_tokens: None,
                effort_tokens: Vec::new(),
                anthropic_thinking_adaptive: None,
                anthropic_thinking_enabled: None,
                anthropic_image_input_supported: None,
            },
            AvailableModel {
                id: "gpt-named".to_owned(),
                name: Some("GPT Named".to_owned()),
                context_tokens: None,
                input_tokens: None,
                output_tokens: None,
                effort_tokens: Vec::new(),
                anthropic_thinking_adaptive: None,
                anthropic_thinking_enabled: None,
                anthropic_image_input_supported: None,
            },
        ]
    );
}

#[test]
fn model_discovery_follows_native_pagination_without_truncating_the_catalog() {
    let workspace_id = WorkspaceId::new("workspace-model-pages").unwrap();
    let target = target(
        "gemini",
        "generate_content",
        "https://gemini.test",
        "/v1beta",
        "gemini-configured",
        "gemini-model-pages",
    );
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), NOW + 1);
    let (mut broker, lease_count) = counting_broker(&target);
    let models = HttpTransport::with_fake(paginated_gemini_model_list)
        .list_models(&workspace_id, &target, &grant, &mut broker, || Ok(NOW))
        .unwrap();
    assert_eq!(lease_count.load(Ordering::SeqCst), 2);

    assert_eq!(
        models,
        vec![
            AvailableModel {
                id: "models/gemini-first".to_owned(),
                name: Some("Gemini First".to_owned()),
                context_tokens: None,
                input_tokens: None,
                output_tokens: None,
                effort_tokens: Vec::new(),
                anthropic_thinking_adaptive: None,
                anthropic_thinking_enabled: None,
                anthropic_image_input_supported: None,
            },
            AvailableModel {
                id: "models/gemini-second".to_owned(),
                name: None,
                context_tokens: None,
                input_tokens: None,
                output_tokens: None,
                effort_tokens: Vec::new(),
                anthropic_thinking_adaptive: None,
                anthropic_thinking_enabled: None,
                anthropic_image_input_supported: None,
            },
        ]
    );
}

#[derive(Debug, Clone, Copy)]
enum PaginatedCatalog {
    Gemini,
    Anthropic,
}

struct PaginatedCatalogObservation {
    result: Result<Vec<AvailableModel>, HttpTransportError>,
    get_count: usize,
    lease_count: usize,
    clock_reads: usize,
    clock: u64,
}

const CATALOG_EXPIRY: u64 = NOW + 1;

fn observe_paginated_catalog(
    provider: PaginatedCatalog,
    expire_after_first_page: bool,
) -> PaginatedCatalogObservation {
    observe_paginated_catalog_with_clock_after_first_page(
        provider,
        expire_after_first_page.then_some(CATALOG_EXPIRY),
    )
}

fn observe_paginated_catalog_with_clock_after_first_page(
    provider: PaginatedCatalog,
    clock_after_first_page: Option<u64>,
) -> PaginatedCatalogObservation {
    let workspace_id = WorkspaceId::new("workspace-model-expiry").unwrap();
    let target = match provider {
        PaginatedCatalog::Gemini => gemini_target(),
        PaginatedCatalog::Anthropic => anthropic_target(),
    };
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), CATALOG_EXPIRY);
    let clock = Arc::new(AtomicU64::new(NOW));
    let clock_reads = Arc::new(AtomicUsize::new(0));
    let get_count = Arc::new(AtomicUsize::new(0));
    let lease_count = Arc::new(AtomicUsize::new(0));
    let mut broker = CountingBroker {
        target: target.clone(),
        calls: Arc::clone(&lease_count),
    };

    let fake_clock = Arc::clone(&clock);
    let fake_get_count = Arc::clone(&get_count);
    let transport = HttpTransport::with_fake(move |request| {
        let page = fake_get_count.fetch_add(1, Ordering::SeqCst);
        assert!(page < 2, "unexpected third catalog GET");
        assert_eq!(request.method, "GET");
        assert_eq!(header(&request, "accept"), Some("application/json"));
        assert!(header(&request, "content-type").is_none());
        assert!(header(&request, "authorization").is_none());
        assert!(request.body.is_empty());
        assert_eq!(request.query.len(), page + 1);

        let body: &[u8] = match provider {
            PaginatedCatalog::Gemini => {
                assert_eq!(request.url, "https://gemini.test/v1beta/models");
                assert_eq!(header(&request, "x-goog-api-key"), Some(SECRET_CANARY));
                assert_eq!(query(&request, "pageSize"), Some("1000"));
                assert_eq!(query(&request, "pageToken"), (page == 1).then_some("next"));
                assert!(query(&request, "key").is_none());
                if page == 0 {
                    br#"{"models":[{"name":"models/gemini-first"}],"nextPageToken":"next"}"#
                } else {
                    br#"{"models":[{"name":"models/gemini-second"}]}"#
                }
            }
            PaginatedCatalog::Anthropic => {
                assert_eq!(request.url, "https://anthropic.test/v1/models");
                assert_eq!(header(&request, "x-api-key"), Some(SECRET_CANARY));
                assert_eq!(header(&request, "anthropic-version"), Some("fixture-v1"));
                assert_eq!(query(&request, "limit"), Some("1000"));
                assert_eq!(
                    query(&request, "after_id"),
                    (page == 1).then_some("claude-first")
                );
                if page == 0 {
                    br#"{"data":[{"id":"claude-first","display_name":"First"}],"has_more":true,"last_id":"claude-first"}"#
                } else {
                    br#"{"data":[{"id":"claude-second","display_name":"Second"}],"has_more":false}"#
                }
            }
        };
        if page == 0
            && let Some(now) = clock_after_first_page
        {
            fake_clock.store(now, Ordering::SeqCst);
        }
        raw_response(200, vec![body.to_vec()])
    });
    let read_clock = Arc::clone(&clock);
    let read_count = Arc::clone(&clock_reads);
    let result = transport.list_models(&workspace_id, &target, &grant, &mut broker, move || {
        read_count.fetch_add(1, Ordering::SeqCst);
        Ok(read_clock.load(Ordering::SeqCst))
    });

    PaginatedCatalogObservation {
        result,
        get_count: get_count.load(Ordering::SeqCst),
        lease_count: lease_count.load(Ordering::SeqCst),
        clock_reads: clock_reads.load(Ordering::SeqCst),
        clock: clock.load(Ordering::SeqCst),
    }
}

fn assert_catalog_stops_when_grant_expires_after_first_page(provider: PaginatedCatalog) {
    let observed = observe_paginated_catalog(provider, true);
    assert_eq!(
        observed.result,
        Err(HttpTransportError::EgressExpired {
            expires_at_unix_ms: CATALOG_EXPIRY,
        }),
        "{provider:?}: actual GETs={}, leases={}, clock_reads={}, clock={}",
        observed.get_count,
        observed.lease_count,
        observed.clock_reads,
        observed.clock,
    );
    assert_eq!(observed.get_count, 1, "{provider:?}: GET count");
    assert_eq!(observed.lease_count, 1, "{provider:?}: lease count");
    assert_eq!(observed.clock_reads, 3, "{provider:?}: clock reads");
}

#[test]
fn model_discovery_gemini_stops_before_next_page_when_grant_expires() {
    assert_catalog_stops_when_grant_expires_after_first_page(PaginatedCatalog::Gemini);
}

#[test]
fn model_discovery_anthropic_stops_before_next_page_when_grant_expires() {
    assert_catalog_stops_when_grant_expires_after_first_page(PaginatedCatalog::Anthropic);
}

#[test]
fn model_discovery_stops_before_next_page_after_expiry_for_both_protocols() {
    for provider in [PaginatedCatalog::Gemini, PaginatedCatalog::Anthropic] {
        let observed = observe_paginated_catalog_with_clock_after_first_page(
            provider,
            Some(CATALOG_EXPIRY + 1),
        );
        assert_eq!(
            observed.result,
            Err(HttpTransportError::EgressExpired {
                expires_at_unix_ms: CATALOG_EXPIRY,
            }),
            "{provider:?}"
        );
        assert_eq!(observed.get_count, 1, "{provider:?}: GET count");
        assert_eq!(observed.lease_count, 1, "{provider:?}: lease count");
        assert_eq!(observed.clock_reads, 3, "{provider:?}: clock reads");
    }
}

fn assert_catalog_pages_remain_available_while_grant_is_valid(provider: PaginatedCatalog) {
    let observed = observe_paginated_catalog(provider, false);
    assert_eq!(observed.get_count, 2, "{provider:?}: GET count");
    assert_eq!(observed.lease_count, 2, "{provider:?}: lease count");
    assert_eq!(observed.clock_reads, 4, "{provider:?}: clock reads");
    assert_eq!(observed.clock, NOW);
    let models = observed.result.expect("both pages form a complete catalog");
    let models: Vec<_> = models
        .iter()
        .map(|model| (model.id.as_str(), model.name.as_deref()))
        .collect();
    let expected = match provider {
        PaginatedCatalog::Gemini => vec![
            ("models/gemini-first", None),
            ("models/gemini-second", None),
        ],
        PaginatedCatalog::Anthropic => vec![
            ("claude-first", Some("First")),
            ("claude-second", Some("Second")),
        ],
    };
    assert_eq!(models, expected);
}

#[test]
fn model_discovery_gemini_reads_both_pages_while_grant_is_valid() {
    assert_catalog_pages_remain_available_while_grant_is_valid(PaginatedCatalog::Gemini);
}

#[test]
fn model_discovery_anthropic_reads_both_pages_while_grant_is_valid() {
    assert_catalog_pages_remain_available_while_grant_is_valid(PaginatedCatalog::Anthropic);
}

#[test]
fn model_discovery_checks_entry_expiry_and_cancel_before_lease() {
    for cancelled in [false, true] {
        let workspace_id = WorkspaceId::new("workspace-model-entry-expiry").unwrap();
        let target = openai_target();
        let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), CATALOG_EXPIRY);
        let (mut broker, lease_count) = counting_broker(&target);
        let get_count = Arc::new(AtomicUsize::new(0));
        let fake_get_count = Arc::clone(&get_count);
        let transport = HttpTransport::with_fake(move |request| {
            fake_get_count.fetch_add(1, Ordering::SeqCst);
            openai_model_list(request)
        });
        if cancelled {
            transport.cancellation().cancel();
        }
        let mut clock_reads = 0;
        let result = transport.list_models(&workspace_id, &target, &grant, &mut broker, || {
            clock_reads += 1;
            Ok(CATALOG_EXPIRY)
        });
        let expected = if cancelled {
            HttpTransportError::ModelDiscoveryCancelled
        } else {
            HttpTransportError::EgressExpired {
                expires_at_unix_ms: CATALOG_EXPIRY,
            }
        };
        assert_eq!(result, Err(expected), "cancelled={cancelled}");
        assert_eq!(get_count.load(Ordering::SeqCst), 0);
        assert_eq!(lease_count.load(Ordering::SeqCst), 0);
        assert_eq!(clock_reads, if cancelled { 0 } else { 1 });
    }
}

#[test]
fn model_discovery_rejects_grants_for_another_workspace_or_target_before_lease() {
    for different_workspace in [false, true] {
        let workspace_id = WorkspaceId::new("workspace-model-scope").unwrap();
        let target = openai_target();
        let grant_workspace = if different_workspace {
            WorkspaceId::new("other-workspace-model-scope").unwrap()
        } else {
            workspace_id.clone()
        };
        let grant_target = if different_workspace {
            target.clone()
        } else {
            anthropic_target()
        };
        let grant = WorkspaceEgressGrant::new(grant_workspace, grant_target, CATALOG_EXPIRY);
        let (mut broker, lease_count) = counting_broker(&target);
        let get_count = Arc::new(AtomicUsize::new(0));
        let fake_get_count = Arc::clone(&get_count);
        let transport = HttpTransport::with_fake(move |request| {
            fake_get_count.fetch_add(1, Ordering::SeqCst);
            openai_model_list(request)
        });
        let result = transport.list_models(&workspace_id, &target, &grant, &mut broker, || Ok(NOW));
        assert_eq!(result, Err(HttpTransportError::EgressDenied));
        assert_eq!(get_count.load(Ordering::SeqCst), 0);
        assert_eq!(lease_count.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn model_discovery_checks_expiry_after_credential_lease_before_first_get() {
    struct AdvancingBroker {
        inner: CountingBroker,
        clock: Arc<AtomicU64>,
    }

    impl CredentialBroker for AdvancingBroker {
        fn lease(&mut self, target: &ProviderTargetV1) -> Option<CredentialLease> {
            let lease = self.inner.lease(target);
            self.clock.store(CATALOG_EXPIRY, Ordering::SeqCst);
            lease
        }
    }

    let workspace_id = WorkspaceId::new("workspace-model-lease-expiry").unwrap();
    let target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), CATALOG_EXPIRY);
    let clock = Arc::new(AtomicU64::new(NOW));
    let (inner, lease_count) = counting_broker(&target);
    let mut broker = AdvancingBroker {
        inner,
        clock: Arc::clone(&clock),
    };
    let get_count = Arc::new(AtomicUsize::new(0));
    let fake_get_count = Arc::clone(&get_count);
    let transport = HttpTransport::with_fake(move |request| {
        fake_get_count.fetch_add(1, Ordering::SeqCst);
        openai_model_list(request)
    });
    let mut clock_reads = 0;
    let result = transport.list_models(&workspace_id, &target, &grant, &mut broker, || {
        clock_reads += 1;
        Ok(clock.load(Ordering::SeqCst))
    });
    assert_eq!(
        result,
        Err(HttpTransportError::EgressExpired {
            expires_at_unix_ms: CATALOG_EXPIRY,
        })
    );
    assert_eq!(lease_count.load(Ordering::SeqCst), 1);
    assert_eq!(get_count.load(Ordering::SeqCst), 0);
    assert_eq!(clock_reads, 2);
}

#[test]
fn model_discovery_rechecks_credentials_after_first_page() {
    struct PageBroker {
        gets: Arc<AtomicUsize>,
        replacement: Option<ProviderTargetV1>,
        calls: usize,
    }

    impl CredentialBroker for PageBroker {
        fn lease(&mut self, target: &ProviderTargetV1) -> Option<CredentialLease> {
            self.calls += 1;
            let target = if self.gets.load(Ordering::SeqCst) == 0 {
                target
            } else {
                self.replacement.as_ref()?
            };
            CredentialLease::new(target, SECRET_CANARY.as_bytes().to_vec()).ok()
        }
    }

    let workspace_id = WorkspaceId::new("workspace-model-page-revocation").unwrap();
    let target = gemini_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), CATALOG_EXPIRY);
    for (replacement, expected) in [
        (None, HttpTransportError::CredentialUnavailable),
        (
            Some(anthropic_target()),
            HttpTransportError::CredentialTargetMismatch,
        ),
    ] {
        let gets = Arc::new(AtomicUsize::new(0));
        let mut broker = PageBroker {
            gets: Arc::clone(&gets),
            replacement,
            calls: 0,
        };
        let transport = HttpTransport::with_fake(move |request| {
            let response = paginated_gemini_model_list(request);
            gets.fetch_add(1, Ordering::SeqCst);
            response
        });
        let result = transport.list_models(&workspace_id, &target, &grant, &mut broker, || Ok(NOW));
        assert_eq!(broker.gets.load(Ordering::SeqCst), 1, "{expected:?}");
        assert_eq!(result, Err(expected));
        assert_eq!(broker.calls, 2);
    }
}

#[test]
fn model_discovery_does_not_mix_accounts_or_echo_the_previous_key_after_rotation() {
    struct RotatingBroker(usize);
    impl CredentialBroker for RotatingBroker {
        fn lease(&mut self, target: &ProviderTargetV1) -> Option<CredentialLease> {
            self.0 += 1;
            let key = if self.0 == 1 {
                SECRET_CANARY
            } else {
                "renewed-key"
            };
            CredentialLease::new(target, key.as_bytes().to_vec()).ok()
        }
    }
    let workspace = WorkspaceId::new("rotated-model-list").unwrap();
    let target = gemini_target();
    let grant = WorkspaceEgressGrant::new(workspace.clone(), target.clone(), NOW + 1);
    let calls = Arc::new(AtomicUsize::new(0));
    let sent = calls.clone();
    let transport = HttpTransport::with_fake(move |request| {
        if sent.fetch_add(1, Ordering::SeqCst) == 0 {
            return paginated_gemini_model_list(request);
        }
        let metadata = json!({"models":[{"name":"models/other","displayName":SECRET_CANARY}]});
        raw_response(200, vec![metadata.to_string().into_bytes()])
    });
    let result = transport.list_models(&workspace, &target, &grant, &mut RotatingBroker(0), || {
        Ok(NOW)
    });
    assert!(!format!("{result:?}").contains(SECRET_CANARY));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("credential changed")
    );
}

#[test]
fn model_discovery_rejects_repeated_cursor_before_a_third_lease() {
    let workspace_id = WorkspaceId::new("workspace-model-repeated-cursor").unwrap();
    let target = gemini_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), CATALOG_EXPIRY);
    let (mut broker, lease_count) = counting_broker(&target);
    let gets = Arc::new(AtomicUsize::new(0));
    let sent = Arc::clone(&gets);
    let transport = HttpTransport::with_fake(move |request| {
        let page = sent.fetch_add(1, Ordering::SeqCst);
        assert!(page < 2, "unexpected third catalog GET");
        assert_eq!(query(&request, "pageToken"), (page == 1).then_some("next"));
        let body = json!({
            "models": [{"name": format!("models/gemini-{page}")}],
            "nextPageToken": "next"
        });
        raw_response(200, vec![body.to_string().into_bytes()])
    });
    let result = transport.list_models(&workspace_id, &target, &grant, &mut broker, || Ok(NOW));
    assert_eq!(result, Err(HttpTransportError::InvalidModelListResponse));
    assert_eq!(gets.load(Ordering::SeqCst), 2);
    assert_eq!(lease_count.load(Ordering::SeqCst), 2);
}

#[test]
fn model_discovery_cancel_during_final_grant_check_prevents_get() {
    let workspace = WorkspaceId::new("cancel-before-get").unwrap();
    let target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace.clone(), target.clone(), CATALOG_EXPIRY);
    let (mut broker, leases) = counting_broker(&target);
    let gets = Arc::new(AtomicUsize::new(0));
    let sent = Arc::clone(&gets);
    let transport = HttpTransport::with_fake(move |request| {
        sent.fetch_add(1, Ordering::SeqCst);
        openai_model_list(request)
    });
    let result = transport.list_models(&workspace, &target, &grant, &mut broker, || {
        if leases.load(Ordering::SeqCst) > 0 {
            transport.cancellation().cancel();
        }
        Ok(NOW)
    });
    assert_eq!(leases.load(Ordering::SeqCst), 1);
    assert_eq!(gets.load(Ordering::SeqCst), 0);
    assert_eq!(result, Err(HttpTransportError::ModelDiscoveryCancelled));
}

#[test]
fn model_discovery_cancel_after_first_page_precedes_clock_and_expiry() {
    for now_after_first_page in [NOW, CATALOG_EXPIRY] {
        let workspace_id = WorkspaceId::new("workspace-model-page-cancel").unwrap();
        let target = gemini_target();
        let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), CATALOG_EXPIRY);
        let (mut broker, lease_count) = counting_broker(&target);
        let clock = Arc::new(AtomicU64::new(NOW));
        let fake_clock = Arc::clone(&clock);
        let get_count = Arc::new(AtomicUsize::new(0));
        let fake_get_count = Arc::clone(&get_count);
        let mut transport = HttpTransport::for_test();
        let cancellation = transport.cancellation();
        transport.fake = Some(Box::new(move |request| {
            fake_get_count.fetch_add(1, Ordering::SeqCst);
            if query(&request, "pageToken").is_none() {
                fake_clock.store(now_after_first_page, Ordering::SeqCst);
                cancellation.cancel();
            }
            paginated_gemini_model_list(request)
        }));
        let mut clock_reads = 0;
        let result = transport.list_models(&workspace_id, &target, &grant, &mut broker, || {
            clock_reads += 1;
            Ok(clock.load(Ordering::SeqCst))
        });
        assert_eq!(result, Err(HttpTransportError::ModelDiscoveryCancelled));
        assert_eq!(get_count.load(Ordering::SeqCst), 1);
        assert_eq!(lease_count.load(Ordering::SeqCst), 1);
        assert_eq!(clock_reads, 2, "clock was read after cancellation");
        assert_eq!(clock.load(Ordering::SeqCst), now_after_first_page);
    }
}

#[test]
fn model_discovery_propagates_clock_errors_after_first_page() {
    for error in [
        HttpTransportError::SystemTimeBeforeUnixEpoch,
        HttpTransportError::SystemTimeOutOfRange,
    ] {
        let workspace_id = WorkspaceId::new("workspace-model-page-clock-error").unwrap();
        let target = gemini_target();
        let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), CATALOG_EXPIRY);
        let (mut broker, lease_count) = counting_broker(&target);
        let get_count = Arc::new(AtomicUsize::new(0));
        let fake_get_count = Arc::clone(&get_count);
        let transport = HttpTransport::with_fake(move |request| {
            fake_get_count.fetch_add(1, Ordering::SeqCst);
            paginated_gemini_model_list(request)
        });
        let error_from_clock = error.clone();
        let mut clock_reads = 0;
        let result = transport.list_models(&workspace_id, &target, &grant, &mut broker, || {
            clock_reads += 1;
            if get_count.load(Ordering::SeqCst) == 0 {
                Ok(NOW)
            } else {
                Err(error_from_clock.clone())
            }
        });
        assert_eq!(result, Err(error));
        assert_eq!(get_count.load(Ordering::SeqCst), 1);
        assert_eq!(lease_count.load(Ordering::SeqCst), 1);
        assert_eq!(clock_reads, 3);
    }
}

#[test]
fn model_discovery_allows_a_single_page_to_finish_after_expiry() {
    let workspace_id = WorkspaceId::new("workspace-model-terminal-page").unwrap();
    let target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), CATALOG_EXPIRY);
    let (mut broker, lease_count) = counting_broker(&target);
    let clock = Arc::new(AtomicU64::new(NOW));
    let fake_clock = Arc::clone(&clock);
    let get_count = Arc::new(AtomicUsize::new(0));
    let fake_get_count = Arc::clone(&get_count);
    let transport = HttpTransport::with_fake(move |request| {
        fake_get_count.fetch_add(1, Ordering::SeqCst);
        fake_clock.store(CATALOG_EXPIRY, Ordering::SeqCst);
        openai_model_list(request)
    });
    let mut clock_reads = 0;
    let models = transport
        .list_models(&workspace_id, &target, &grant, &mut broker, || {
            clock_reads += 1;
            Ok(clock.load(Ordering::SeqCst))
        })
        .expect("an already sent final page may complete after expiry");
    assert_eq!(
        models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["gpt-live", "gpt-named"]
    );
    assert_eq!(get_count.load(Ordering::SeqCst), 1);
    assert_eq!(lease_count.load(Ordering::SeqCst), 1);
    assert_eq!(clock_reads, 2);
    assert_eq!(clock.load(Ordering::SeqCst), CATALOG_EXPIRY);
}

#[test]
fn model_discovery_keeps_in_flight_abort_after_clock_advances() {
    let workspace_id = WorkspaceId::new("workspace-model-local-abort").unwrap();
    let target = gemini_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), CATALOG_EXPIRY);
    let (mut broker, lease_count) = counting_broker(&target);
    let clock = Arc::new(AtomicU64::new(NOW));
    let fake_clock = Arc::clone(&clock);
    let get_count = Arc::new(AtomicUsize::new(0));
    let fake_get_count = Arc::clone(&get_count);
    let transport = HttpTransport::with_fake(move |request| {
        fake_get_count.fetch_add(1, Ordering::SeqCst);
        let mut response = paginated_gemini_model_list(request);
        fake_clock.store(CATALOG_EXPIRY, Ordering::SeqCst);
        response.transport_end = NativeTransportEnd::LocalAbort;
        response
    });
    let mut clock_reads = 0;
    let result = transport.list_models(&workspace_id, &target, &grant, &mut broker, || {
        clock_reads += 1;
        Ok(clock.load(Ordering::SeqCst))
    });
    assert_eq!(result, Err(HttpTransportError::ModelDiscoveryCancelled));
    assert_eq!(get_count.load(Ordering::SeqCst), 1);
    assert_eq!(lease_count.load(Ordering::SeqCst), 1);
    assert_eq!(clock_reads, 2);
    assert_eq!(clock.load(Ordering::SeqCst), CATALOG_EXPIRY);
}

#[test]
fn model_discovery_keeps_later_page_http_and_json_errors_after_clock_advances() {
    for malformed_json in [false, true] {
        let workspace_id = WorkspaceId::new("workspace-model-later-page-error").unwrap();
        let target = gemini_target();
        let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), CATALOG_EXPIRY);
        let (mut broker, lease_count) = counting_broker(&target);
        let clock = Arc::new(AtomicU64::new(NOW));
        let fake_clock = Arc::clone(&clock);
        let get_count = Arc::new(AtomicUsize::new(0));
        let fake_get_count = Arc::clone(&get_count);
        let transport = HttpTransport::with_fake(move |request| {
            let page = fake_get_count.fetch_add(1, Ordering::SeqCst);
            let mut response = paginated_gemini_model_list(request);
            if page == 1 {
                fake_clock.store(CATALOG_EXPIRY, Ordering::SeqCst);
                if malformed_json {
                    response.chunks = vec![b"{".to_vec()];
                } else {
                    response.status = Some(503);
                    response.chunks.clear();
                }
            }
            response
        });
        let mut clock_reads = 0;
        let result = transport.list_models(&workspace_id, &target, &grant, &mut broker, || {
            clock_reads += 1;
            Ok(clock.load(Ordering::SeqCst))
        });
        let expected = if malformed_json {
            HttpTransportError::InvalidModelListResponse
        } else {
            HttpTransportError::ModelDiscoveryHttpStatus {
                status: 503,
                policy: ProviderEndpointPolicy::Https,
                retry_after_utc: None,
            }
        };
        assert_eq!(result, Err(expected), "malformed_json={malformed_json}");
        assert_eq!(get_count.load(Ordering::SeqCst), 2);
        assert_eq!(lease_count.load(Ordering::SeqCst), 2);
        assert_eq!(clock_reads, 4);
        assert_eq!(clock.load(Ordering::SeqCst), CATALOG_EXPIRY);
    }
}

#[test]
fn kimi_model_discovery_keeps_its_reported_context_limit() {
    let workspace_id = WorkspaceId::new("workspace-kimi-model-discovery").unwrap();
    let target = target(
        "kimi",
        "chat_completions",
        "https://kimi.test",
        "/v1",
        "kimi-configured",
        "kimi-model-discovery",
    );
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), NOW + 1);
    let mut broker = PlaceholderBroker::for_target(&target);
    let models = HttpTransport::with_fake(kimi_model_list)
        .list_models(&workspace_id, &target, &grant, &mut broker, || Ok(NOW))
        .unwrap();

    assert_eq!(models[0].id, "kimi-k2");
    assert_eq!(models[0].context_tokens, Some(262144));
    assert_eq!(models[0].input_tokens, None);
    assert_eq!(models[0].output_tokens, None);
}

#[test]
fn model_discovery_rejects_malformed_or_secret_echoed_metadata_without_leaking_it() {
    let workspace_id = WorkspaceId::new("workspace-model-errors").unwrap();
    let target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), NOW + 1);

    let mut malformed_broker = PlaceholderBroker::for_target(&target);
    let malformed = HttpTransport::with_fake(malformed_model_list)
        .list_models(
            &workspace_id,
            &target,
            &grant,
            &mut malformed_broker,
            || Ok(NOW),
        )
        .unwrap_err();
    assert_eq!(malformed, HttpTransportError::InvalidModelListResponse);
    assert!(!format!("{malformed:?} {malformed}").contains(SECRET_CANARY));

    let mut echoed_broker = PlaceholderBroker::for_target(&target);
    let echoed = HttpTransport::with_fake(echoed_secret_model_list)
        .list_models(&workspace_id, &target, &grant, &mut echoed_broker, || {
            Ok(NOW)
        })
        .unwrap_err();
    assert_eq!(echoed, HttpTransportError::InvalidModelListResponse);
    assert!(!format!("{echoed:?} {echoed}").contains(SECRET_CANARY));
}

#[test]
fn model_discovery_rejects_a_credential_echoed_as_an_effort_choice() {
    let workspace = WorkspaceId::new("effort-echo").unwrap();
    let target = anthropic_target();
    let grant = WorkspaceEgressGrant::new(workspace.clone(), target.clone(), NOW + 1);
    let mut broker = PlaceholderBroker::for_target(&target);
    let transport = HttpTransport::with_fake(|_| {
        let page = json!({
            "data":[{"id":"example","capabilities":{
                "effort":{"supported":true,(SECRET_CANARY):{"supported":true}}
            }}],
            "has_more":false
        });
        raw_response(200, vec![page.to_string().into_bytes()])
    });
    let result = transport.list_models(&workspace, &target, &grant, &mut broker, || Ok(NOW));
    assert!(!format!("{result:?}").contains(SECRET_CANARY));
    assert_eq!(result, Err(HttpTransportError::InvalidModelListResponse));
}

#[test]
fn model_discovery_loopback_denial_does_not_ask_for_a_key() {
    let local = target(
        "custom",
        "chat_completions",
        "http://127.0.0.1:11434",
        "/v1",
        "local-model",
        "local-service",
    );
    let workspace = WorkspaceId::new("loopback-denied").unwrap();
    let grant = WorkspaceEgressGrant::new(workspace.clone(), local.clone(), NOW + 1);
    for status in [401, 403] {
        let mut transport = HttpTransport::new(&local).unwrap();
        transport.fake = Some(Box::new(move |request| {
            assert_eq!(request.method, "GET");
            assert!(header(&request, "authorization").is_none());
            raw_response(status, Vec::new())
        }));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut broker = CountingEmptyBroker(calls.clone());
        let error = transport
            .list_models(&workspace, &local, &grant, &mut broker, || Ok(NOW))
            .unwrap_err();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let message = error.to_string();
        assert!(message.contains(&format!("HTTP {status}")), "{message}");
        assert!(
            message.contains("Loopback HTTP sends no credentials"),
            "{message}"
        );
    }
}

#[test]
fn model_discovery_http_errors_keep_status_and_show_actionable_wait_hints() {
    let workspace_id = WorkspaceId::new("workspace-model-http-errors").unwrap();
    let target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), NOW + 1);

    for (fake, status, expected) in [
        (
            model_list_unauthorized as fn(FakeHttpsRequest) -> RawHttpsResponse,
            401,
            "Provider authentication was rejected (HTTP 401). Check the configured credentials.",
        ),
        (
            model_list_forbidden,
            403,
            "Provider access was denied (HTTP 403). Check permission for the configured resource.",
        ),
        (
            model_list_rate_limited,
            429,
            "Provider reported an HTTP 429 request limit. The service's Retry-After time, rounded up to the second, is Wed, 21 Oct 2015 07:28:00 GMT.",
        ),
    ] {
        MODEL_DISCOVERY_ERROR_GET_COUNT.store(0, Ordering::SeqCst);
        let mut broker = PlaceholderBroker::for_target(&target);
        let error = HttpTransport::with_fake(fake)
            .list_models(&workspace_id, &target, &grant, &mut broker, || Ok(NOW))
            .unwrap_err();
        assert_eq!(MODEL_DISCOVERY_ERROR_GET_COUNT.load(Ordering::SeqCst), 1);
        let expected_retry_after = (status == 429).then_some("Wed, 21 Oct 2015 07:28:00 GMT");
        assert!(matches!(
            &error,
            HttpTransportError::ModelDiscoveryHttpStatus {
                status: actual_status,
                policy: ProviderEndpointPolicy::Https,
                retry_after_utc,
            } if *actual_status == status
                && retry_after_utc.as_deref() == expected_retry_after
        ));
        assert_eq!(error.to_string(), expected);
    }

    MODEL_DISCOVERY_ERROR_GET_COUNT.store(0, Ordering::SeqCst);
    let mut broker = PlaceholderBroker::for_target(&target);
    let non_error_http_status = HttpTransport::with_fake(model_list_created)
        .list_models(&workspace_id, &target, &grant, &mut broker, || Ok(NOW))
        .unwrap_err();
    assert_eq!(MODEL_DISCOVERY_ERROR_GET_COUNT.load(Ordering::SeqCst), 1);
    assert_eq!(
        non_error_http_status.to_string(),
        "Provider model discovery returned HTTP status 201"
    );
}

fn redirect(_: FakeHttpsRequest) -> RawHttpsResponse {
    raw_response(307, Vec::new())
}

fn oversized(_: FakeHttpsRequest) -> RawHttpsResponse {
    raw_response(200, vec![vec![b'x'; MAX_NATIVE_EXCHANGE_BYTES], vec![b'y']])
}

fn oversized_authentication_error(_: FakeHttpsRequest) -> RawHttpsResponse {
    raw_response(401, vec![vec![b'x'; MAX_NATIVE_EXCHANGE_BYTES], vec![b'y']])
}

fn accepts_large_request(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert!(request.body.len() > 1024 * 1024);
    assert!(request.body.len() <= MAX_NATIVE_REQUEST_BYTES);
    raw_response(200, Vec::new())
}

fn unexpected_request(_: FakeHttpsRequest) -> RawHttpsResponse {
    panic!("request over the bound reached the transport");
}

fn io_error(_: FakeHttpsRequest) -> RawHttpsResponse {
    RawHttpsResponse {
        status: None,
        retry_after_utc: None,
        retry_advice: None,
        body_code: None,
        chunks: Vec::new(),
        transport_end: NativeTransportEnd::IoError,
        diagnostic_event_type: None,
    }
}

fn live_chat_response(request: FakeHttpsRequest) -> RawHttpsResponse {
    let _ = fixed_request(request);
    let frame = |value| format!("data: {value}\n\n").into_bytes();
    raw_response(
        200,
        vec![
            frame(json!({
                "id": "live-response",
                "model": "fixture-model",
                "choices": [{
                    "index": 0,
                    "delta": {"role": "assistant", "content": "Hel"},
                    "finish_reason": null
                }]
            })),
            frame(json!({
                "id": "live-response",
                "model": "fixture-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "content": "lo",
                        "tool_calls": [{
                            "index": 0,
                            "id": "live-call",
                            "type": "function",
                            "function": {
                                "name": "workspace.read",
                                "arguments": "{\"path\":"
                            }
                        }]
                    },
                    "finish_reason": null
                }]
            })),
            frame(json!({
                "id": "live-response",
                "model": "fixture-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": {"arguments": "\"README.md\"}"}
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            })),
            b"data: [DONE]\n\n".to_vec(),
        ],
    )
}

fn history_goal_report_chat_response(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert_eq!(request.method, "POST");
    assert_eq!(request.url, "https://deepseek.test/v1/chat/completions");
    assert_eq!(header(&request, "content-type"), Some("application/json"));
    assert_eq!(header(&request, "accept"), Some("text/event-stream"));
    assert_eq!(
        header(&request, "authorization"),
        Some("Bearer placeholder-provider-secret-canary")
    );
    assert!(request.query.is_empty());

    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    let advertised = body["tools"].as_array().unwrap();
    assert_eq!(advertised.len(), 1);
    assert_eq!(advertised[0]["function"]["name"], "workspace_read");
    let history_wire_name = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message.get("tool_calls"))
        .flat_map(|calls| calls.as_array().unwrap())
        .find(|call| call["id"] == "goal-report-prior-call")
        .unwrap()["function"]["name"]
        .as_str()
        .unwrap();
    assert_eq!(history_wire_name, "agent_goal_report");

    let frame = |value| format!("data: {value}\n\n").into_bytes();
    raw_response(
        200,
        vec![
            frame(json!({
                "id": "history-goal-report-response",
                "model": "fixture-model",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "goal-report-repeat-call",
                            "type": "function",
                            "function": {
                                "name": history_wire_name,
                                "arguments": "{\"schema_version\":1,\"status\":\"complete\",\"reason\":\"finished\"}"
                            }
                        }, {
                            "index": 1,
                            "id": "unknown-tool-call",
                            "type": "function",
                            "function": {
                                "name": "agent_unknown_tool",
                                "arguments": "{}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            })),
            b"data: [DONE]\n\n".to_vec(),
        ],
    )
}

fn live_openai_response(request: FakeHttpsRequest) -> RawHttpsResponse {
    let _ = fixed_request(request);
    let mut sequence = 0u64;
    let mut frame = |mut value: serde_json::Value| {
        value
            .as_object_mut()
            .expect("OpenAI fixture event must be an object")
            .insert("sequence_number".to_owned(), json!(sequence));
        sequence += 1;
        let event_type = value["type"].as_str().unwrap();
        format!("event: {event_type}\ndata: {value}\n\n").into_bytes()
    };
    raw_response(
        200,
        vec![
            frame(json!({
                "type": "response.created",
                "response": {"id": "live-openai-response", "object": "response", "status": "in_progress"}
            })),
            frame(json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"id": "live-openai-message", "type": "message", "role": "assistant", "status": "in_progress", "content": []}
            })),
            frame(json!({
                "type": "response.content_part.added",
                "item_id": "live-openai-message",
                "output_index": 0,
                "content_index": 0,
                "part": {"type": "output_text", "text": "", "annotations": []}
            })),
            frame(json!({
                "type": "response.output_text.delta",
                "item_id": "live-openai-message",
                "output_index": 0,
                "content_index": 0,
                "delta": "Hel"
            })),
            frame(json!({
                "type": "response.output_text.done",
                "item_id": "live-openai-message",
                "output_index": 0,
                "content_index": 0,
                "text": "Hel"
            })),
            frame(json!({
                "type": "response.content_part.done",
                "item_id": "live-openai-message",
                "output_index": 0,
                "content_index": 0,
                "part": {"type": "output_text", "text": "Hel", "annotations": []}
            })),
            frame(json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {"id": "live-openai-message", "type": "message", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Hel"}]}
            })),
            frame(json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": {"id": "live-openai-call-item", "type": "function_call", "call_id": "live-openai-call", "name": "workspace.read", "arguments": "", "status": "in_progress"}
            })),
            frame(json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "live-openai-call-item",
                "output_index": 1,
                "delta": "{\"path\":\""
            })),
            frame(json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "live-openai-call-item",
                "output_index": 1,
                "delta": "README.md\"}"
            })),
            frame(json!({
                "type": "response.function_call_arguments.done",
                "item_id": "live-openai-call-item",
                "output_index": 1,
                "arguments": "{\"path\":\"README.md\"}"
            })),
            frame(json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {"id": "live-openai-call-item", "type": "function_call", "call_id": "live-openai-call", "name": "workspace.read", "arguments": "{\"path\":\"README.md\"}", "status": "completed"}
            })),
            frame(json!({
                "type": "response.completed",
                "response": {
                    "id": "live-openai-response",
                    "object": "response",
                    "status": "completed",
                    "output": [
                        {"id": "live-openai-message", "type": "message", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Hel"}]},
                        {"id": "live-openai-call-item", "type": "function_call", "call_id": "live-openai-call", "name": "workspace.read", "arguments": "{\"path\":\"README.md\"}", "status": "completed"}
                    ]
                }
            })),
            b"data: [DONE]\n\n".to_vec(),
        ],
    )
}

fn live_gemini_response(request: FakeHttpsRequest) -> RawHttpsResponse {
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.url,
        "https://gemini.test/v1beta/models/fixture-model:streamGenerateContent"
    );
    assert_eq!(header(&request, "content-type"), Some("application/json"));
    assert_eq!(header(&request, "accept"), Some("text/event-stream"));
    assert_eq!(header(&request, "x-goog-api-key"), Some(SECRET_CANARY));
    assert_eq!(query(&request, "alt"), Some("sse"));
    assert!(!request.body.is_empty());
    let frame = |value: serde_json::Value| format!("data: {value}\n\n").into_bytes();
    raw_response(
        200,
        vec![
            frame(json!({
                "responseId": "live-gemini-response",
                "candidates": [{"index": 0, "content": {"role": "model", "parts": [
                    {"text": "live-gemini-private", "thought": true, "thoughtSignature": "live-gemini-signature"}
                ]}}]
            })),
            frame(json!({
                "responseId": "live-gemini-response",
                "candidates": [{"index": 0, "content": {"role": "model", "parts": [{"text": "Hel"}]}}]
            })),
            frame(json!({
                "responseId": "live-gemini-response",
                "candidates": [{"index": 0, "content": {"role": "model", "parts": [
                    {"text": "lo"},
                    {"functionCall": {"id": "live-gemini-call", "name": "workspace.read", "args": {"path": "README.md"}}}
                ]}}]
            })),
            frame(json!({
                "responseId": "live-gemini-response",
                "candidates": [{"index": 0, "content": {"role": "model", "parts": [
                    {"functionCall": {"name": "workspace.read", "args": {"path": "Cargo.toml"}}}
                ]}, "finishReason": "STOP"}]
            })),
            frame(json!({
                "responseId": "live-gemini-response",
                "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 8, "totalTokenCount": 11}
            })),
        ],
    )
}

fn live_anthropic_response(request: FakeHttpsRequest) -> RawHttpsResponse {
    let _ = fixed_request(request);
    let frame = |event: &str, value: serde_json::Value| {
        format!("event: {event}\ndata: {value}\n\n").into_bytes()
    };
    raw_response(
        200,
        vec![
            frame(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": {
                        "id": "live-anthropic-response",
                        "type": "message",
                        "role": "assistant",
                        "content": [],
                        "model": "fixture-model",
                        "stop_reason": null,
                        "stop_sequence": null,
                        "usage": {"input_tokens": 1, "output_tokens": 0}
                    }
                }),
            ),
            frame(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {"type": "thinking", "thinking": "", "signature": ""}
                }),
            ),
            frame(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "thinking_delta", "thinking": "private"}
                }),
            ),
            frame(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "signature_delta", "signature": "signature"}
                }),
            ),
            frame(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
            frame(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": {"type": "text", "text": ""}
                }),
            ),
            frame(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": {"type": "text_delta", "text": "Hel"}
                }),
            ),
            frame(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": {"type": "text_delta", "text": "lo"}
                }),
            ),
            frame(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 1}),
            ),
            frame(
                "message_delta",
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
            ),
            frame("message_stop", json!({"type": "message_stop"})),
        ],
    )
}

fn live_deepseek_reasoning_chunks() -> Vec<Vec<u8>> {
    let frame = |value| format!("data: {value}\n\n").into_bytes();
    vec![
        frame(json!({
            "id": "reasoning-response",
            "model": "fixture-model",
            "choices": [{
                "index": 0,
                "delta": {"reasoning_content": "private-reasoning"},
                "finish_reason": null
            }]
        })),
        frame(json!({
            "id": "reasoning-response",
            "model": "fixture-model",
            "choices": [{
                "index": 0,
                "delta": {"content": "visible"},
                "finish_reason": "stop"
            }]
        })),
        b"data: [DONE]\n\n".to_vec(),
    ]
}

fn live_deepseek_reasoning_response(request: FakeHttpsRequest) -> RawHttpsResponse {
    let _ = fixed_request(request);
    raw_response(200, live_deepseek_reasoning_chunks())
}

struct StatefulChatAdapter {
    adapter: ChatCompletionsAdapter,
    normalizations: Arc<AtomicUsize>,
}

struct RejectingAdapter;

impl NativeProviderRequestEncoder for RejectingAdapter {
    fn select_model(
        &mut self,
        _model: codepursuit_core::ProviderModelIdentity,
        _effort: Option<crate::NativeReasoningEffort>,
        _anthropic_thinking: Option<crate::AnthropicThinking>,
        _gemini_thinking: Option<crate::GeminiThinking>,
    ) -> Result<(), crate::ProviderAdapterError> {
        unreachable!("rejection fixture does not select models")
    }
    fn encode_request(
        &self,
        _request: &ProviderRequest,
        _max_output_tokens: Option<std::num::NonZeroU32>,
    ) -> Result<EncodedProviderRequest, crate::ProviderAdapterError> {
        Err(ProviderToolDefinition::new("", "", json!({})).unwrap_err())
    }
}

impl NativeProviderAdapter for RejectingAdapter {
    fn normalize(
        &self,
        _attempt_id: &ModelAttemptId,
        _chunks: &[Vec<u8>],
        _transport_end: NativeTransportEnd,
    ) -> Vec<ProviderEvent> {
        unreachable!("encoding failure must not reach Provider normalization")
    }
}

impl NativeProviderRequestEncoder for StatefulChatAdapter {
    fn select_model(
        &mut self,
        model: codepursuit_core::ProviderModelIdentity,
        effort: Option<crate::NativeReasoningEffort>,
        anthropic_thinking: Option<crate::AnthropicThinking>,
        gemini_thinking: Option<crate::GeminiThinking>,
    ) -> Result<(), crate::ProviderAdapterError> {
        self.adapter
            .select_model(model, effort, anthropic_thinking, gemini_thinking)
    }
    fn encode_request(
        &self,
        request: &ProviderRequest,
        max_output_tokens: Option<std::num::NonZeroU32>,
    ) -> Result<EncodedProviderRequest, crate::ProviderAdapterError> {
        self.adapter.encode_request(request, max_output_tokens)
    }
}

impl NativeProviderAdapter for StatefulChatAdapter {
    fn normalize(
        &self,
        attempt_id: &ModelAttemptId,
        chunks: &[Vec<u8>],
        transport_end: NativeTransportEnd,
    ) -> Vec<ProviderEvent> {
        let invocation = self.normalizations.fetch_add(1, Ordering::Relaxed);
        let mut events = self.adapter.normalize(attempt_id, chunks, transport_end);
        if invocation > 0
            && let Some(ProviderEvent::AssistantTextDelta { fragment, .. }) = events
                .iter_mut()
                .find(|event| matches!(event, ProviderEvent::AssistantTextDelta { .. }))
        {
            fragment.push_str("-polluted-by-prior-normalize");
        }
        events
    }
}

fn chat_port(
    workspace_id: &WorkspaceId,
    target: &ProviderTargetV1,
    adapter: Box<dyn NativeProviderAdapter>,
) -> HttpProviderPort {
    HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        adapter,
        HttpTransport::with_fake(live_chat_response),
        WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), u64::MAX),
        Box::new(PlaceholderBroker::for_target(target)),
    )
}

fn stateful_chat_port(
    workspace_id: &WorkspaceId,
    target: &ProviderTargetV1,
) -> (HttpProviderPort, Arc<AtomicUsize>) {
    let normalizations = Arc::new(AtomicUsize::new(0));
    let adapter = StatefulChatAdapter {
        adapter: ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::Custom)
            .unwrap(),
        normalizations: normalizations.clone(),
    };
    (
        chat_port(workspace_id, target, Box::new(adapter)),
        normalizations,
    )
}

#[test]
fn request_encoding_failure_stops_before_transport() {
    let workspace_id = WorkspaceId::new("workspace-encoding-failure").unwrap();
    let target = openai_target();
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(RejectingAdapter),
        HttpTransport::with_fake(fixed_request),
        WorkspaceEgressGrant::new(workspace_id, target.clone(), u64::MAX),
        Box::new(PlaceholderBroker::for_target(&target)),
    );
    let error = ProviderPort::send(
        &mut port,
        ProviderRequest::Start {
            attempt_id: ModelAttemptId::new("encoding-failure").unwrap(),
            context: ContextCompiler::default()
                .compile(ContextEpoch(1), &[])
                .unwrap(),
        },
    )
    .unwrap_err();

    assert_eq!(
        error.kind(),
        &RuntimePortErrorKind::ProviderDispatchNotStarted
    );
    assert_eq!(
        error.detail(),
        "Provider Tool requires a name and object input schema"
    );
}

#[test]
fn oversized_response_keeps_a_safe_terminal_reason_for_the_session() {
    let workspace_id = WorkspaceId::new("workspace-response-limit").unwrap();
    let target = openai_target();
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(OpenAiResponsesAdapter::new(target.clone()).unwrap()),
        HttpTransport::with_fake(oversized),
        WorkspaceEgressGrant::new(workspace_id, target.clone(), u64::MAX),
        Box::new(PlaceholderBroker::for_target(&target)),
    );
    let events = ProviderPort::send(
        &mut port,
        ProviderRequest::Start {
            attempt_id: ModelAttemptId::new("response-limit").unwrap(),
            context: ContextCompiler::default()
                .compile(ContextEpoch(0), &[])
                .unwrap(),
        },
    )
    .unwrap();
    let [
        ProviderEvent::TransportEnded { .. },
        ProviderEvent::Terminal { terminal, .. },
    ] = events.as_slice()
    else {
        panic!("a truncated response must not produce accepted items or Tool calls")
    };
    assert_eq!(
        terminal.outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );
    assert!(
        matches!(terminal.cause(), Some(ProviderTerminalCause::UnknownLifecycle(reason))
        if reason.as_str() == "Provider response exceeds its byte bound")
    );
    assert!(!format!("{events:?}").contains(SECRET_CANARY));
}

#[test]
fn large_request_is_accepted_and_oversized_request_stops_before_network() {
    let workspace_id = WorkspaceId::new("workspace-request-bound").unwrap();
    let target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), NOW + 1);

    let request = encoded_request_with_tool_description(1024 * 1024);
    let mut broker = PlaceholderBroker::for_target(&target);
    HttpTransport::with_fake(accepts_large_request)
        .exchange(
            &workspace_id,
            &target,
            &grant,
            &request,
            &mut broker,
            || Ok(NOW),
        )
        .unwrap();

    let oversized = encoded_request_with_tool_description(MAX_NATIVE_REQUEST_BYTES + 1);
    assert!(oversized.body().len() > MAX_NATIVE_REQUEST_BYTES);
    let mut broker = PlaceholderBroker::for_target(&target);
    assert_eq!(
        transport_error(HttpTransport::with_fake(unexpected_request).exchange(
            &workspace_id,
            &target,
            &grant,
            &oversized,
            &mut broker,
            || Ok(NOW),
        )),
        HttpTransportError::RequestTooLarge
    );
}

fn exchange(
    transport: &HttpTransport,
    workspace_id: &WorkspaceId,
    target: &ProviderTargetV1,
    grant: &WorkspaceEgressGrant,
    broker: &mut dyn CredentialBroker,
) -> Result<NativeHttpsExchange, HttpTransportError> {
    transport.exchange(
        workspace_id,
        target,
        grant,
        &encoded_request(),
        broker,
        || Ok(NOW),
    )
}

fn transport_error(result: Result<NativeHttpsExchange, HttpTransportError>) -> HttpTransportError {
    match result {
        Err(error) => error,
        Ok(_) => panic!("Provider exchange unexpectedly succeeded"),
    }
}

fn assert_egress_denied(
    workspace_id: &WorkspaceId,
    target: &ProviderTargetV1,
    grant: &WorkspaceEgressGrant,
) {
    let mut broker = PlaceholderBroker::for_target(target);
    assert_eq!(
        transport_error(exchange(
            &HttpTransport::with_fake(fixed_request),
            workspace_id,
            target,
            grant,
            &mut broker,
        )),
        HttpTransportError::EgressDenied
    );
}

#[test]
fn seven_surfaces_use_fixed_https_paths_and_auth_placement() {
    let workspace_id = WorkspaceId::new("workspace-transport").unwrap();
    let cases = [
        openai_target(),
        target(
            "anthropic",
            "messages",
            "https://anthropic.test",
            "/v1",
            "claude-fixture",
            "anthropic-destination",
        ),
        target(
            "gemini",
            "generate_content",
            "https://gemini.test",
            "/v1beta",
            "gemini-2.5-flash",
            "gemini-destination",
        ),
        target(
            "deepseek",
            "chat_completions",
            "https://deepseek.test",
            "/",
            "deepseek-fixture",
            "deepseek-destination",
        ),
        target(
            "deepseek",
            "responses",
            "https://deepseek.test",
            "/",
            "deepseek-flash",
            "deepseek-responses-destination",
        ),
        target(
            "zai",
            "chat_completions",
            "https://zai.test",
            "/api/paas/v4",
            "glm-fixture",
            "zai-destination",
        ),
        target(
            "kimi",
            "chat_completions",
            "https://kimi.test",
            "/v1",
            "kimi-fixture",
            "kimi-destination",
        ),
        target(
            "custom",
            "chat_completions",
            "https://custom.test",
            "/v1",
            "custom-fixture",
            "custom-destination",
        ),
    ];

    for target in cases {
        let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), NOW + 1);
        let mut broker = PlaceholderBroker::for_target(&target);
        exchange(
            &HttpTransport::with_fake(fixed_request),
            &workspace_id,
            &target,
            &grant,
            &mut broker,
        )
        .unwrap();
    }
}

#[test]
fn gemini_accepts_models_resource_name_without_rewriting_target_identity() {
    let workspace_id = WorkspaceId::new("workspace-gemini-resource-model").unwrap();
    let target = target(
        "gemini",
        "generate_content",
        "https://gemini.test",
        "/v1beta",
        "models/gemini-2.5-flash",
        "gemini-resource-model-destination",
    );
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), NOW + 1);
    let mut broker = PlaceholderBroker::for_target(&target);

    exchange(
        &HttpTransport::with_fake(gemini_resource_model_request),
        &workspace_id,
        &target,
        &grant,
        &mut broker,
    )
    .expect("a Models API resource name is a valid Gemini target");
    assert_eq!(target.model().as_str(), "models/gemini-2.5-flash");
}

#[test]
fn gemini_rejects_empty_models_resource_name_segment() {
    let target = target(
        "gemini",
        "generate_content",
        "https://gemini.test",
        "/v1beta",
        "models/",
        "gemini-empty-model",
    );

    assert!(matches!(
        endpoint(&target),
        Err(HttpTransportError::InvalidEndpointTarget)
    ));
}

#[test]
fn egress_grant_is_bound_to_workspace_target_and_lifetime() {
    let workspace_id = WorkspaceId::new("workspace-egress").unwrap();
    let original = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), original.clone(), NOW + 1);

    assert_egress_denied(
        &WorkspaceId::new("other-workspace").unwrap(),
        &original,
        &grant,
    );
    for changed in [
        target(
            "openai",
            "responses",
            "https://other-openai.test",
            "/v1",
            "fixture-model",
            "openai-destination",
        ),
        target(
            "openai",
            "responses",
            "https://openai.test",
            "/v2",
            "fixture-model",
            "openai-destination",
        ),
        target(
            "openai",
            "responses",
            "https://openai.test",
            "/v1",
            "fixture-model",
            "changed-destination",
        ),
    ] {
        assert_egress_denied(&workspace_id, &changed, &grant);
    }

    let expired = WorkspaceEgressGrant::new(workspace_id.clone(), original.clone(), NOW);
    let mut broker = PlaceholderBroker::for_target(&original);
    let error = transport_error(HttpTransport::with_fake(unexpected_request).exchange(
        &workspace_id,
        &original,
        &expired,
        &encoded_request(),
        &mut broker,
        || Ok(NOW),
    ));
    assert_eq!(
        error,
        HttpTransportError::EgressExpired {
            expires_at_unix_ms: NOW,
        }
    );
    assert_eq!(
        error.to_string(),
        "Workspace egress grant expired at Unix time 50000 ms"
    );
}

#[test]
fn egress_is_allowed_before_expiry_and_expires_before_broker_or_transport() {
    let workspace_id = WorkspaceId::new("workspace-egress-expiry-boundary").unwrap();
    let target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), NOW + 1);

    let mut before_expiry_broker = PlaceholderBroker::for_target(&target);
    HttpTransport::with_fake(fixed_request)
        .exchange(
            &workspace_id,
            &target,
            &grant,
            &encoded_request(),
            &mut before_expiry_broker,
            || Ok(NOW),
        )
        .expect("a matching grant allows dispatch before expiry");

    let broker_calls = Arc::new(AtomicUsize::new(0));
    let mut at_expiry_broker = CountingBroker {
        target: target.clone(),
        calls: broker_calls.clone(),
    };
    let error = transport_error(HttpTransport::with_fake(unexpected_request).exchange(
        &workspace_id,
        &target,
        &grant,
        &encoded_request(),
        &mut at_expiry_broker,
        || Ok(NOW + 1),
    ));
    assert_eq!(
        error,
        HttpTransportError::EgressExpired {
            expires_at_unix_ms: NOW + 1,
        }
    );
    assert_eq!(broker_calls.load(Ordering::Relaxed), 0);
}

#[test]
fn retry_preflight_and_send_share_scope_and_credential_checks() {
    let workspace_id = WorkspaceId::new("workspace-retry-preflight").unwrap();
    let target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), u64::MAX);
    let sends = Arc::new(AtomicUsize::new(0));
    let observed_sends = Arc::clone(&sends);
    let transport = HttpTransport::with_fake(move |request| {
        observed_sends.fetch_add(1, Ordering::SeqCst);
        fixed_request(request)
    });
    let (broker, leases) = counting_broker(&target);
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(OpenAiResponsesAdapter::new(target.clone()).unwrap()),
        transport,
        grant,
        Box::new(broker),
    );
    port.check_successor_request_ready().unwrap();
    assert_eq!(leases.load(Ordering::SeqCst), 1);
    assert_eq!(sends.load(Ordering::SeqCst), 0);
    port.send(empty_start_request("after-retry-preflight"))
        .unwrap();
    assert_eq!(leases.load(Ordering::SeqCst), 2);
    assert_eq!(sends.load(Ordering::SeqCst), 1);

    let expired = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), 0);
    let (broker, leases) = counting_broker(&target);
    let mut expired_port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(OpenAiResponsesAdapter::new(target.clone()).unwrap()),
        HttpTransport::with_fake(unexpected_request),
        expired,
        Box::new(broker),
    );
    let error = expired_port.check_successor_request_ready().unwrap_err();
    assert_eq!(
        error.kind(),
        &RuntimePortErrorKind::ProviderDispatchNotStarted
    );
    assert_eq!(
        error.detail(),
        "Workspace egress grant expired at Unix time 0 ms"
    );
    assert_eq!(leases.load(Ordering::SeqCst), 0);

    let calls = Arc::new(AtomicUsize::new(0));
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), u64::MAX);
    let mut missing_port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(OpenAiResponsesAdapter::new(target.clone()).unwrap()),
        HttpTransport::with_fake(unexpected_request),
        grant,
        Box::new(CountingEmptyBroker(Arc::clone(&calls))),
    );
    let error = missing_port.check_successor_request_ready().unwrap_err();
    assert_eq!(
        error.kind(),
        &RuntimePortErrorKind::ProviderDispatchNotStarted
    );
    assert_eq!(error.detail(), "Provider credential is unavailable");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let wrong_target = anthropic_target();
    let (broker, leases) = counting_broker(&wrong_target);
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), u64::MAX);
    let mut mismatched_port = HttpProviderPort::new(
        workspace_id,
        target.clone(),
        Box::new(OpenAiResponsesAdapter::new(target).unwrap()),
        HttpTransport::with_fake(unexpected_request),
        grant,
        Box::new(broker),
    );
    let error = mismatched_port.check_successor_request_ready().unwrap_err();
    assert_eq!(
        error.kind(),
        &RuntimePortErrorKind::ProviderDispatchNotStarted
    );
    assert_eq!(
        error.detail(),
        "Provider credential lease does not match the target"
    );
    assert_eq!(leases.load(Ordering::SeqCst), 1);
}

#[test]
fn parallel_model_requests_reacquire_credentials_after_rotation_and_logout() {
    use std::sync::Mutex;

    struct Account {
        token: Arc<Mutex<Option<&'static str>>>,
        requested: mpsc::Sender<()>,
    }
    impl CredentialBroker for Account {
        fn lease(&mut self, target: &ProviderTargetV1) -> Option<CredentialLease> {
            self.requested.send(()).unwrap();
            let value = (*self.token.lock().unwrap())?;
            CredentialLease::new(target, value.as_bytes().to_vec()).ok()
        }
    }

    let workspace = WorkspaceId::new("parallel-renewal").unwrap();
    let target = openai_target();
    let account = Arc::new(Mutex::new(Some("initial-token")));
    let posts = Arc::new(AtomicUsize::new(0));
    let (requested, waiting) = mpsc::channel();
    let mut ports = [(); 2].map(|_| {
        let sent = Arc::clone(&posts);
        let mut port = HttpProviderPort::new(
            workspace.clone(),
            target.clone(),
            Box::new(OpenAiResponsesAdapter::new(target.clone()).unwrap()),
            HttpTransport::with_fake(move |request| {
                assert_eq!(
                    header(&request, "authorization"),
                    Some("Bearer renewed-token")
                );
                sent.fetch_add(1, Ordering::SeqCst);
                raw_response(401, Vec::new())
            }),
            WorkspaceEgressGrant::new(workspace.clone(), target.clone(), u64::MAX),
            Box::new(Account {
                token: Arc::clone(&account),
                requested: requested.clone(),
            }),
        );
        port.check_successor_request_ready().unwrap();
        port
    });
    assert_eq!(
        waiting.try_iter().count(),
        2,
        "both preflights need a lease"
    );

    // Hold both leases while the synthetic account renews. Only the broker
    // owns the refresh. Each port must still honor its own cancellation.
    let mut sent = 0;
    for (renewed, cancel_first, expected_posts) in [
        (Some("renewed-token"), false, 2),
        (Some("renewed-token"), true, 3),
        (None, false, 3),
    ] {
        let cancel = ports[0].prepare_dispatch();
        thread::scope(|scope| {
            let mut token = account.lock().unwrap();
            *token = None;
            for (index, port) in ports.iter_mut().enumerate() {
                scope.spawn(move || {
                    let result = port.send(empty_start_request("renewed"));
                    if renewed.is_none() || (cancel_first && index == 0) {
                        let error = result.unwrap_err();
                        assert_eq!(
                            error.kind(),
                            &RuntimePortErrorKind::ProviderDispatchNotStarted
                        );
                        let reason = if renewed.is_none() {
                            "unavailable"
                        } else {
                            "cancelled"
                        };
                        assert!(error.detail().contains(reason));
                    } else {
                        let events = result.unwrap();
                        assert!(matches!(terminal(&events).cause(),
                            Some(ProviderTerminalCause::Failure(error))
                                if error.class() == ProviderFailureClass::Authentication));
                    }
                });
            }
            for _ in 0..2 {
                waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            assert_eq!(posts.load(Ordering::SeqCst), sent);
            if cancel_first {
                cancel.cancel();
            }
            *token = renewed;
        });
        sent = posts.load(Ordering::SeqCst);
        assert_eq!(sent, expected_posts);
    }
    for port in &mut ports {
        let error = port.send(empty_start_request("logged-out")).unwrap_err();
        assert_eq!(
            error.kind(),
            &RuntimePortErrorKind::ProviderDispatchNotStarted
        );
    }
    assert_eq!(posts.load(Ordering::SeqCst), sent);
    *account.lock().unwrap() = Some("renewed-token");
    ports[0].send(empty_start_request("reselected")).unwrap();
    assert_eq!(posts.load(Ordering::SeqCst), sent + 1);
}

#[test]
fn grant_expiry_during_credential_renewal_prevents_the_model_post() {
    let workspace = WorkspaceId::new("expiry-renewal").unwrap();
    let target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace.clone(), target.clone(), NOW + 1);
    let (mut broker, leases) = counting_broker(&target);
    let clock = || Ok(NOW + leases.load(Ordering::SeqCst) as u64);
    let result = HttpTransport::with_fake(unexpected_request).exchange(
        &workspace,
        &target,
        &grant,
        &encoded_request(),
        &mut broker,
        clock,
    );
    assert_eq!(
        transport_error(result),
        HttpTransportError::EgressExpired {
            expires_at_unix_ms: NOW + 1
        }
    );
    assert_eq!(leases.load(Ordering::SeqCst), 1);
}

#[test]
fn cancellation_during_credential_renewal_prevents_the_model_post() {
    struct CancelOnLease(ProviderTransportCancellation);
    impl CredentialBroker for CancelOnLease {
        fn lease(&mut self, target: &ProviderTargetV1) -> Option<CredentialLease> {
            self.0.cancel();
            CredentialLease::new(target, SECRET_CANARY.as_bytes().to_vec()).ok()
        }
    }
    let workspace = WorkspaceId::new("cancel-renewal").unwrap();
    let target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace.clone(), target.clone(), NOW + 1);
    let posts = Arc::new(AtomicUsize::new(0));
    let sent = Arc::clone(&posts);
    let transport = HttpTransport::with_fake(move |request| {
        sent.fetch_add(1, Ordering::SeqCst);
        fixed_request(request)
    });
    let mut broker = CancelOnLease(transport.cancellation());
    let error = transport_error(exchange(
        &transport,
        &workspace,
        &target,
        &grant,
        &mut broker,
    ));
    assert_eq!(posts.load(Ordering::SeqCst), 0);
    assert_eq!(error, HttpTransportError::CancelledBeforeDispatch);

    let transport = HttpTransport::with_fake(unexpected_request);
    let (mut broker, leases) = counting_broker(&target);
    let clock = || {
        if leases.load(Ordering::SeqCst) > 0 {
            transport.cancellation().cancel();
        }
        Ok(NOW)
    };
    let result = transport.exchange(
        &workspace,
        &target,
        &grant,
        &encoded_request(),
        &mut broker,
        clock,
    );
    assert_eq!(
        transport_error(result),
        HttpTransportError::CancelledBeforeDispatch
    );
}

#[test]
fn retry_preflight_preserves_cancellation_and_loopback_needs_no_lease() {
    let workspace_id = WorkspaceId::new("workspace-retry-cancel").unwrap();
    let provider_target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), provider_target.clone(), u64::MAX);
    let (broker, leases) = counting_broker(&provider_target);
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        provider_target.clone(),
        Box::new(OpenAiResponsesAdapter::new(provider_target).unwrap()),
        HttpTransport::with_fake(unexpected_request),
        grant,
        Box::new(broker),
    );
    let cancellation = port.prepare_dispatch();
    cancellation.cancel();
    port.check_successor_request_ready().unwrap();
    let error = port
        .send(empty_start_request("cancelled-after-preflight"))
        .unwrap_err();
    assert_eq!(
        error.kind(),
        &RuntimePortErrorKind::ProviderDispatchNotStarted
    );
    assert!(error.detail().contains("cancelled"));
    assert_eq!(leases.load(Ordering::SeqCst), 1);

    let local = target(
        "custom",
        "chat_completions",
        "http://127.0.0.1:11434",
        "/v1",
        "fixture-model",
        "loopback-retry",
    );
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), local.clone(), NOW + 1);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut broker = CountingEmptyBroker(Arc::clone(&calls));
    HttpTransport::new_for_local_http_test()
        .check_successor_request_ready(&workspace_id, &local, &grant, &mut broker, NOW)
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn redirect_secret_and_response_bound_fail_closed() {
    let workspace_id = WorkspaceId::new("workspace-policy").unwrap();
    let provider_target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), provider_target.clone(), NOW + 1);

    let mut broker = PlaceholderBroker::for_target(&provider_target);
    let error = transport_error(exchange(
        &HttpTransport::with_fake(redirect),
        &workspace_id,
        &provider_target,
        &grant,
        &mut broker,
    ));
    assert_eq!(error, HttpTransportError::RedirectRejected);
    assert!(!format!("{error:?} {error}").contains(SECRET_CANARY));

    let mut broker = PlaceholderBroker::for_target(&provider_target);
    let mut live_callbacks = 0;
    assert_eq!(
        transport_error(HttpTransport::with_fake(oversized).exchange_with_chunks(
            &workspace_id,
            &provider_target,
            &grant,
            &encoded_request(),
            &mut broker,
            || Ok(NOW),
            &mut |_| live_callbacks += 1,
        )),
        HttpTransportError::ResponseTooLarge
    );
    assert_eq!(live_callbacks, 0);

    let http_target = target(
        "openai",
        "responses",
        "http://openai.test",
        "/v1",
        "fixture-model",
        "openai-destination",
    );
    let http_grant = WorkspaceEgressGrant::new(workspace_id.clone(), http_target.clone(), NOW + 1);
    let mut broker = PlaceholderBroker::for_target(&http_target);
    assert_eq!(
        transport_error(exchange(
            &HttpTransport::with_fake(fixed_request),
            &workspace_id,
            &http_target,
            &http_grant,
            &mut broker,
        )),
        HttpTransportError::InvalidEndpointTarget
    );

    let wrong_credential_target = target(
        "openai",
        "responses",
        "https://other-openai.test",
        "/v1",
        "fixture-model",
        "other-destination",
    );
    let mut broker = PlaceholderBroker::for_target(&wrong_credential_target);
    assert_eq!(
        transport_error(exchange(
            &HttpTransport::with_fake(fixed_request),
            &workspace_id,
            &provider_target,
            &grant,
            &mut broker,
        )),
        HttpTransportError::CredentialTargetMismatch
    );

    let invalid_revision = ProviderTargetV1::new(
        ProviderKind::new("anthropic").unwrap(),
        ProviderEndpointV1::new("https://anthropic.test", "/v1", "anthropic-destination").unwrap(),
        AccountProfileIdentity::profile("anthropic-profile").unwrap(),
        ProviderApiSurfaceV1::new("messages", "revision\nheader").unwrap(),
        ProviderModelIdentity::new("claude-fixture").unwrap(),
        ProviderTransportOptionsFingerprint::new("transport-v1").unwrap(),
    );
    let invalid_revision_grant =
        WorkspaceEgressGrant::new(workspace_id.clone(), invalid_revision.clone(), NOW + 1);
    let mut broker = PlaceholderBroker::for_target(&invalid_revision);
    assert_eq!(
        transport_error(exchange(
            &HttpTransport::with_fake(fixed_request),
            &workspace_id,
            &invalid_revision,
            &invalid_revision_grant,
            &mut broker,
        )),
        HttpTransportError::InvalidEndpointTarget
    );
}

#[test]
fn transport_end_and_http_status_normalize_to_typed_terminals() {
    let workspace_id = WorkspaceId::new("workspace-terminal").unwrap();
    let target = openai_target();
    let grant = WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), NOW + 1);
    let adapter = OpenAiResponsesAdapter::new(target.clone()).unwrap();
    let transport = HttpTransport::with_fake(|request| {
        let mut response = fixed_request(request);
        response.transport_end = NativeTransportEnd::LocalAbort;
        response
    });
    let mut broker = PlaceholderBroker::for_target(&target);
    let cancelled_request = empty_start_request("cancelled");
    let cancelled = transport
        .exchange(
            &workspace_id,
            &target,
            &grant,
            &encoded_request(),
            &mut broker,
            || Ok(NOW),
        )
        .unwrap()
        .normalize_for_request(
            &adapter,
            &cancelled_request,
            &ModelAttemptId::new("cancelled").unwrap(),
        );
    assert!(cancelled.iter().any(|event| matches!(
        event,
        ProviderEvent::Terminal { terminal, .. }
            if terminal.cause() == Some(&ProviderTerminalCause::LocalTransportAbort)
    )));

    let mut broker = PlaceholderBroker::for_target(&target);
    let io_error_request = empty_start_request("io-error");
    let failed = exchange(
        &HttpTransport::with_fake(io_error),
        &workspace_id,
        &target,
        &grant,
        &mut broker,
    )
    .unwrap()
    .normalize_for_request(
        &adapter,
        &io_error_request,
        &ModelAttemptId::new("io-error").unwrap(),
    );
    assert!(failed.iter().any(|event| matches!(
        event,
        ProviderEvent::Terminal { terminal, .. }
            if terminal.cause() == Some(&ProviderTerminalCause::AbnormalEof)
    )));

    for (status, expected) in [
        (400, ProviderFailureClass::InvalidRequest),
        (401, ProviderFailureClass::Authentication),
        (403, ProviderFailureClass::Authentication),
        (402, ProviderFailureClass::QuotaOrBilling),
        (404, ProviderFailureClass::InvalidRequest),
        (408, ProviderFailureClass::Transport),
        (422, ProviderFailureClass::InvalidRequest),
        (429, ProviderFailureClass::RateLimit),
        (500, ProviderFailureClass::ProviderError),
        (503, ProviderFailureClass::Overload),
    ] {
        let attempt = format!("status-{status}");
        let request = empty_start_request(&attempt);
        let events = NativeHttpsExchange {
            request_lease: None,
            status: Some(status),
            retry_after_utc: None,
            retry_advice: None,
            body_code: None,
            chunks: Vec::new(),
            transport_end: NativeTransportEnd::CleanEof,
            diagnostic_event_type: None,
        }
        .normalize_for_request(&adapter, &request, &ModelAttemptId::new(attempt).unwrap());
        let failure = match terminal(&events).cause() {
            Some(ProviderTerminalCause::Failure(error)) => error,
            cause => panic!("expected safe HTTP failure, got {cause:?}"),
        };
        assert_eq!(failure.class(), expected);
        assert!(failure.message().contains(&format!("HTTP {status}")));
        if status == 404 {
            assert_eq!(
                failure.message(),
                "Provider rejected the request (HTTP 404)."
            );
        }
    }

    let mut broker = PlaceholderBroker::for_target(&target);
    let oversized_auth_request = empty_start_request("oversized-auth-error");
    let events = exchange(
        &HttpTransport::with_fake(oversized_authentication_error),
        &workspace_id,
        &target,
        &grant,
        &mut broker,
    )
    .unwrap()
    .normalize_for_request(
        &adapter,
        &oversized_auth_request,
        &ModelAttemptId::new("oversized-auth-error").unwrap(),
    );
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::Terminal { terminal, .. }
            if matches!(terminal.cause(), Some(ProviderTerminalCause::Failure(error)) if error.class() == ProviderFailureClass::Authentication)
    )));
}

fn http_503_events(headers: &[(&str, &str)]) -> Vec<ProviderEvent> {
    struct UnreadBody;

    impl io::Read for UnreadBody {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("a 503 response body is not read to determine retry advice");
        }
    }

    let mut response = ureq::http::Response::builder().status(503);
    for (name, value) in headers {
        response = response.header(*name, *value);
    }
    let response = response
        .body(ureq::Body::builder().reader(UnreadBody))
        .unwrap();
    let transport = HttpTransport::for_test();
    let mut chunks = 0;
    let raw = transport.read_response(Ok(response), None, &mut |_| chunks += 1);
    assert_eq!(raw.transport_end, NativeTransportEnd::CleanEof);
    assert!(raw.chunks.is_empty());
    assert_eq!(chunks, 0);
    let attempt_id = ModelAttemptId::new("http-503-advice").unwrap();
    finish_response(raw).unwrap().normalize_for_request(
        &OpenAiResponsesAdapter::new(openai_target()).unwrap(),
        &empty_start_request(attempt_id.as_str()),
        &attempt_id,
    )
}

fn http_failure(events: &[ProviderEvent]) -> &SafeProviderError {
    match terminal(events).cause() {
        Some(ProviderTerminalCause::Failure(error)) => error,
        cause => panic!("expected safe HTTP failure, got {cause:?}"),
    }
}

#[test]
fn http_503_advice_comes_from_response_headers_and_preserves_retry_deadlines() {
    let missing = http_503_events(&[]);
    let failure = http_failure(&missing);
    assert_eq!(failure.class(), ProviderFailureClass::Overload);
    assert_eq!(
        failure
            .retry_advice()
            .map(|advice| advice.not_before_unix_ms()),
        Some(None)
    );

    let explicit_true = http_503_events(&[("x-should-retry", "TRUE")]);
    assert_eq!(
        http_failure(&explicit_true)
            .retry_advice()
            .map(|advice| advice.not_before_unix_ms()),
        Some(None)
    );

    let absolute = http_503_events(&[("retry-after", FIXED_RETRY_AFTER)]);
    let failure = http_failure(&absolute);
    let expected_ms: u64 = httpdate::parse_http_date(FIXED_RETRY_AFTER)
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
        .try_into()
        .unwrap();
    assert_eq!(
        failure
            .retry_advice()
            .map(|advice| advice.not_before_unix_ms()),
        Some(Some(expected_ms))
    );
    assert!(failure.message().contains(FIXED_RETRY_AFTER));

    let before = SystemTime::now();
    let delayed = http_503_events(&[("retry-after", "3600")]);
    let after = SystemTime::now();
    let failure = http_failure(&delayed);
    let deadline_ms = failure
        .retry_advice()
        .and_then(ProviderRetryAdvice::not_before_unix_ms)
        .unwrap();
    let deadline = UNIX_EPOCH + Duration::from_millis(deadline_ms);
    assert!(deadline >= before + Duration::from_secs(3600));
    assert!(deadline <= after + Duration::from_secs(3601));
    let shown_deadline = failure
        .message()
        .split_once("rounded up to the second, is ")
        .and_then(|(_, tail)| tail.strip_suffix('.'))
        .and_then(|date| httpdate::parse_http_date(date).ok())
        .expect("the HTTP 503 failure shows its Retry-After deadline");
    assert_eq!(shown_deadline, deadline);
}

#[test]
fn invalid_or_prohibiting_503_headers_do_not_fall_back_to_default_advice() {
    let cases: &[(&str, &[(&str, &str)])] = &[
        ("invalid delay", &[("retry-after", "later")]),
        ("overflow delay", &[("retry-after", "18446744073709551615")]),
        (
            "repeated delay",
            &[("retry-after", "1"), ("retry-after", "1")],
        ),
        ("prohibited", &[("x-should-retry", "false")]),
        ("invalid retry directive", &[("x-should-retry", "perhaps")]),
        (
            "contradictory directive",
            &[("x-should-retry", "true"), ("x-should-retry", "false")],
        ),
        (
            "repeated directive",
            &[("x-should-retry", "true"), ("x-should-retry", "true")],
        ),
        ("combined directive", &[("x-should-retry", "true, false")]),
        (
            "prohibited with delay",
            &[
                ("x-should-retry", "false"),
                ("retry-after", FIXED_RETRY_AFTER),
            ],
        ),
    ];
    for (label, headers) in cases {
        let events = http_503_events(headers);
        let failure = http_failure(&events);
        assert!(failure.retry_advice().is_none(), "{label}");
        assert!(failure.message().contains("HTTP 503"), "{label}");
        if *label == "prohibited with delay" {
            assert!(failure.message().contains(FIXED_RETRY_AFTER));
        }
    }
}

#[test]
fn retry_advice_requires_the_503_header_path_and_a_complete_transport_status() {
    let adapter = OpenAiResponsesAdapter::new(openai_target()).unwrap();
    let attempt_id = ModelAttemptId::new("retry-status-boundary").unwrap();
    let request = empty_start_request(attempt_id.as_str());

    // A classified status alone is not evidence of the retry headers.
    let events = finish_response(raw_response(503, Vec::new()))
        .unwrap()
        .normalize_for_request(&adapter, &request, &attempt_id);
    assert!(http_failure(&events).retry_advice().is_none());

    let cancelled_transport = HttpTransport::for_test();
    cancelled_transport.cancellation().cancel();
    let response = ureq::http::Response::builder()
        .status(503)
        .body(ureq::Body::builder().reader(io::Cursor::new(Vec::<u8>::new())))
        .unwrap();
    let raw = cancelled_transport.read_response(Ok(response), None, &mut |_| {});
    let events =
        finish_response(raw)
            .unwrap()
            .normalize_for_request(&adapter, &request, &attempt_id);
    assert!(http_failure(&events).retry_advice().is_none());

    for transport_end in [
        NativeTransportEnd::IoError,
        NativeTransportEnd::Pending,
        NativeTransportEnd::LocalAbort,
    ] {
        let mut response = raw_response(503, Vec::new());
        response.retry_advice = Some(ProviderRetryAdvice::new(None));
        response.transport_end = transport_end;
        let events = finish_response(response).unwrap().normalize_for_request(
            &adapter,
            &request,
            &attempt_id,
        );
        assert!(
            !matches!(terminal(&events).cause(), Some(ProviderTerminalCause::Failure(error))
                if error.retry_advice().is_some()),
            "{transport_end:?}"
        );
        if transport_end == NativeTransportEnd::LocalAbort {
            assert_eq!(
                terminal(&events).cause(),
                Some(&ProviderTerminalCause::LocalTransportAbort)
            );
        }
    }

    let stream = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"resp-fail\",\"object\":\"response\",\"status\":\"in_progress\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"sequence_number\":1,\"output_index\":0,\"item\":{\"id\":\"msg-partial\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"in_progress\",\"content\":[]}}\n\n",
        "event: response.content_part.added\n",
        "data: {\"type\":\"response.content_part.added\",\"sequence_number\":2,\"item_id\":\"msg-partial\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"\",\"annotations\":[]}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"sequence_number\":3,\"item_id\":\"msg-partial\",\"output_index\":0,\"content_index\":0,\"delta\":\"partial\"}\n\n",
        "event: response.failed\n",
        "data: {\"type\":\"response.failed\",\"sequence_number\":4,\"response\":{\"id\":\"resp-fail\",\"object\":\"response\",\"status\":\"failed\",\"error\":{\"code\":\"service_unavailable\",\"message\":\"unavailable\"}}}\n\n",
        "data: [DONE]\n\n",
    );
    let events = finish_response(raw_response(200, vec![stream.as_bytes().to_vec()]))
        .unwrap()
        .normalize_for_request(&adapter, &request, &attempt_id);
    let failure = http_failure(&events);
    assert_eq!(failure.class(), ProviderFailureClass::Overload);
    assert!(failure.retry_advice().is_none());
}

#[test]
fn http_input_limits_keep_the_status_and_discard_the_error_body() {
    let adapter = OpenAiResponsesAdapter::new(openai_target()).unwrap();
    let attempt = ModelAttemptId::new("input-limit").unwrap();
    let request = empty_start_request(attempt.as_str());
    for (target, status, body, code) in [
        (
            openai_target(),
            400,
            json!({"error":{"code":"context_length_exceeded","message":SECRET_CANARY}}),
            "context_length_exceeded",
        ),
        (
            anthropic_target(),
            400,
            json!({"error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum"}}),
            "context_length_exceeded",
        ),
        (
            gemini_target(),
            400,
            json!({"error":{"code":400,"status":"INVALID_ARGUMENT","message":"The input token count (210000) exceeds the maximum number of tokens allowed (200000)."}}),
            "context_length_exceeded",
        ),
        (
            openai_target(),
            400,
            json!({"error":{"code":"request_too_large"}}),
            "request_too_large",
        ),
        (
            openai_target(),
            413,
            json!(SECRET_CANARY),
            "request_too_large",
        ),
        (
            openai_target(),
            400,
            json!({"error":{"code":"invalid_request_error","message":"Unknown tool"}}),
            "invalid_request",
        ),
    ] {
        let response = ureq::http::Response::builder()
            .status(status)
            .body(ureq::Body::builder().reader(io::Cursor::new(body.to_string().into_bytes())))
            .unwrap();
        let raw = HttpTransport::for_test().read_response(Ok(response), Some(&target), &mut |_| {
            panic!("error reached preview")
        });
        let events = finish_response(raw)
            .unwrap()
            .normalize_for_request(&adapter, &request, &attempt);
        let error = http_failure(&events);
        assert_eq!(error.class(), ProviderFailureClass::InvalidRequest);
        assert_eq!(error.code(), code, "{target:?}");
        assert!(error.message().contains(&format!("HTTP {status}")));
        assert!(error.retry_advice().is_none());
        assert!(!format!("{events:?}").contains(SECRET_CANARY));
    }
}

#[test]
fn http_429_retry_requires_a_temporary_code_and_an_explicit_deadline() {
    assert_http_429_retry_policy(openai_target());
    assert_http_429_retry_policy(deepseek_responses_target());
}

fn assert_http_429_retry_policy(target: ProviderTargetV1) {
    let adapter = OpenAiResponsesAdapter::new(target.clone()).unwrap();
    let attempt = ModelAttemptId::new("http-429-advice").unwrap();
    let failure = |error: serde_json::Value, headers: &[(&str, &str)]| {
        let mut builder = ureq::http::Response::builder().status(429);
        for &(key, value) in headers {
            builder = builder.header(key, value);
        }
        let body = serde_json::to_vec(&json!({"error":error})).unwrap();
        let response = builder
            .body(ureq::Body::builder().reader(io::Cursor::new(body)))
            .unwrap();
        let raw = HttpTransport::for_test().read_response(Ok(response), Some(&target), &mut |_| {
            panic!("error body reached live preview")
        });
        let events = finish_response(raw).unwrap().normalize_for_request(
            &adapter,
            &empty_start_request(attempt.as_str()),
            &attempt,
        );
        http_failure(&events).clone()
    };
    let retry = [("retry-after", FIXED_RETRY_AFTER)];
    let temporary = json!({"code":"rate_limit_exceeded", "message":SECRET_CANARY});
    let limited = failure(temporary.clone(), &retry);
    assert_eq!(limited.class(), ProviderFailureClass::RateLimit);
    assert!(limited.message().contains(FIXED_RETRY_AFTER));
    assert!(!limited.message().contains(SECRET_CANARY));
    assert_eq!(
        limited.retry_advice().unwrap().not_before_unix_ms(),
        Some(1_445_412_480_000)
    );
    for headers in [
        &[][..],
        &[("retry-after", "later")],
        &[("retry-after", "1"), ("retry-after", "2")],
        &[("retry-after", "1"), ("x-should-retry", "false")],
    ] {
        assert!(failure(temporary.clone(), headers).retry_advice().is_none());
    }
    for error in [
        json!({"code":"credit_balance_exhausted", "type":"rate_limit_error"}),
        json!({"type":"insufficient_quota"}),
        json!({"code":"insufficient_quota", "type":"rate_limit_error"}),
        json!({"code":"rate_limit_exceeded", "type":"insufficient_quota"}),
        json!({"code":"rate_limit_exceeded", "type":"credit_balance_exhausted"}),
        json!({"code":"api_key_spend_limit_exceeded", "type":"rate_limit_error"}),
    ] {
        let exhausted = failure(error, &retry);
        assert_eq!(exhausted.class(), ProviderFailureClass::QuotaOrBilling);
        assert!(exhausted.retry_advice().is_none());
    }
    for unknown in [
        json!({"message":"rate_limit_exceeded"}),
        json!({"code":"unknown", "message":"credit_balance_exhausted"}),
    ] {
        let failure = failure(unknown, &retry);
        assert_eq!(failure.class(), ProviderFailureClass::RateLimit);
        assert!(failure.message().contains(FIXED_RETRY_AFTER));
        assert!(failure.retry_advice().is_none());
    }
}

#[test]
fn responses_limit_hints_are_safe_and_never_trigger_stream_replay() {
    assert_responses_limit_hints(openai_target());
    assert_responses_limit_hints(deepseek_responses_target());
}

fn assert_responses_limit_hints(target: ProviderTargetV1) {
    let adapter = OpenAiResponsesAdapter::new(target).unwrap();
    let attempt = ModelAttemptId::new("responses-stream-limit").unwrap();
    for (code, class) in [
        (
            "credit_balance_exhausted",
            ProviderFailureClass::QuotaOrBilling,
        ),
        ("rate_limit_exceeded", ProviderFailureClass::RateLimit),
        ("insufficient_quota", ProviderFailureClass::QuotaOrBilling),
    ] {
        let error = json!({"code":code, "message":SECRET_CANARY,
            "headers":{"Retry-After":FIXED_RETRY_AFTER, "x-request-id":ERROR_HEADER_CANARY}});
        let created = json!({"type":"response.created", "sequence_number":0,
            "response":{"id":"resp","object":"response","status":"in_progress"}});
        for end in [
            json!({"type":"error", "sequence_number":1, "code":code,
                "message":SECRET_CANARY,"headers":error["headers"]}),
            json!({"type":"error", "sequence_number":1, "error":error}),
            json!({"type":"response.failed", "sequence_number":1, "response":{
                "id":"resp","object":"response","status":"failed","error":error}}),
        ] {
            let events = adapter.normalize(
                &attempt,
                &[format!("data: {created}\n\ndata: {end}\n\n").into_bytes()],
                NativeTransportEnd::CleanEof,
            );
            let failure = http_failure(&events);
            assert_eq!(failure.class(), class, "{events:?}");
            assert!(failure.retry_advice().is_none());
            if class == ProviderFailureClass::RateLimit {
                assert!(failure.message().contains(FIXED_RETRY_AFTER));
            }
            let trace = format!("{events:?}");
            assert!(!trace.contains(SECRET_CANARY) && !trace.contains(ERROR_HEADER_CANARY));
            assert!(!trace.contains("credit_balance_exhausted"));
        }
    }
}

#[test]
fn deepseek_responses_credit_failure_preserves_reported_usage_without_retry() {
    let adapter = OpenAiResponsesAdapter::new(deepseek_responses_target()).unwrap();
    let created = json!({"type":"response.created", "sequence_number":0, "response":{
        "id":"resp","object":"response","status":"in_progress"}});
    let failed = json!({"type":"response.failed", "sequence_number":1, "response":{
        "id":"resp","object":"response","status":"failed",
        "error":{"code":"credit_balance_exhausted","type":"rate_limit_error","message":SECRET_CANARY},
        "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}});
    let events = adapter.normalize(
        &ModelAttemptId::new("deepseek-credit-failure").unwrap(),
        &[format!("data: {created}\n\ndata: {failed}\n\n").into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    let failure = http_failure(&events);
    assert_eq!(failure.class(), ProviderFailureClass::QuotaOrBilling);
    assert!(failure.retry_advice().is_none());
    assert!(matches!(
        events.as_slice(),
        [
            ProviderEvent::UsageObserved { usage, .. },
            ProviderEvent::TransportEnded { .. },
            ProviderEvent::Terminal { .. }
        ] if usage.finality() == codepursuit_core::UsageFinality::Final && usage.total_tokens() == Some(5)
    ));
    assert!(!format!("{events:?}").contains(SECRET_CANARY));
}

#[test]
fn chat_attributes_usage_without_persisting_credentials_or_private_routes() {
    let private = "/tenant/private-canary/v1";
    for (path, requested, echo, expected) in [
        (
            private,
            "requested",
            format!("served-{SECRET_CANARY}"),
            None,
        ),
        (private, "requested", format!("served-{private}"), None),
        (
            "/v1",
            "org/v1-small",
            "org/v1-small".to_owned(),
            Some("org/v1-small"),
        ),
    ] {
        let workspace_id = WorkspaceId::new("chat-usage").unwrap();
        let target = target(
            "custom",
            "chat_completions",
            "https://custom.test",
            path,
            requested,
            "custom-destination",
        );
        let adapter =
            ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::Custom).unwrap();
        let mut port = HttpProviderPort::new(
            workspace_id.clone(),
            target.clone(),
            Box::new(adapter),
            HttpTransport::with_fake(move |_| {
                let frame = json!({"id":"chat","model":echo,"choices":[{"index":0,"delta":{"role":"assistant","content":"done"},"finish_reason":"stop"}],
                   "usage":{"prompt_tokens":5,"completion_tokens":6,"total_tokens":11}});
                raw_response(
                    200,
                    vec![format!("data: {frame}\n\ndata: [DONE]\n\n").into_bytes()],
                )
            }),
            WorkspaceEgressGrant::new(workspace_id, target.clone(), u64::MAX),
            Box::new(PlaceholderBroker::for_target(&target)),
        );
        let events = port.send(empty_start_request("chat-usage")).unwrap();
        let models = terminal(&events).models().unwrap();
        assert_eq!(models.requested(), target.model());
        assert_eq!(models.reported().map(|model| model.as_str()), expected);
        assert!(!format!("{events:?}").contains(SECRET_CANARY));
        assert!(events.iter().any(|event| matches!(event, ProviderEvent::UsageObserved{usage,..}
        if usage.finality() == codepursuit_core::UsageFinality::Final && usage.total_tokens() == Some(11))));
    }
}

#[test]
fn chat_usage_before_stream_error_is_provisional() {
    let adapter = ChatCompletionsAdapter::new(
        target(
            "custom",
            "chat_completions",
            "http://127.0.0.1:1",
            "/v1",
            "model",
            "test",
        ),
        ChatCompletionsDialect::Custom,
    )
    .unwrap();
    let partial = json!({"id":"chat", "model":"model", "choices":[],
        "usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}});
    let error = json!({"error":{"code":"insufficient_quota","message":SECRET_CANARY}});
    let events = adapter.normalize(
        &ModelAttemptId::new("chat-usage-failure").unwrap(),
        &[format!("data: {partial}\n\ndata: {error}\n\n").into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        http_failure(&events).class(),
        ProviderFailureClass::QuotaOrBilling
    );
    assert!(events.iter().any(|event| matches!(event, ProviderEvent::UsageObserved{usage,..}
        if usage.finality() == codepursuit_core::UsageFinality::Provisional && usage.total_tokens() == Some(4))));
}

#[test]
fn anthropic_stream_spend_limit_overrides_generic_rate_limit_type() {
    let adapter = AnthropicMessagesAdapter::new(anthropic_target()).unwrap();
    let body = json!({
        "type":"error",
        "error":{"type":"rate_limit_error", "details":{"error_code":"enforced_spend_limit_reached"}, "message":SECRET_CANARY}
    });
    let events = adapter.normalize(
        &ModelAttemptId::new("anthropic-spend-limit").unwrap(),
        &[format!("event: error\ndata: {body}\n\n").into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        http_failure(&events).class(),
        ProviderFailureClass::QuotaOrBilling
    );
    assert!(http_failure(&events).retry_advice().is_none());
    assert!(!format!("{events:?}").contains(SECRET_CANARY));
}

#[test]
fn native_http_429_reads_and_discards_the_bounded_provider_error_body() {
    struct CountedBody {
        body: Vec<u8>,
        reads: Arc<AtomicUsize>,
        bytes_read: Arc<AtomicUsize>,
        offset: usize,
    }

    impl io::Read for CountedBody {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let remaining = &self.body[self.offset..];
            let count = remaining.len().min(buffer.len());
            buffer[..count].copy_from_slice(&remaining[..count]);
            self.offset += count;
            self.bytes_read.fetch_add(count, Ordering::SeqCst);
            Ok(count)
        }
    }

    let openai_target_value = openai_target();
    let adapter = OpenAiResponsesAdapter::new(openai_target_value.clone()).unwrap();
    let transport = HttpTransport::for_test();
    let reads = Arc::new(AtomicUsize::new(0));
    let bytes_read = Arc::new(AtomicUsize::new(0));
    let body = format!(
        r#"{{"error":{{"code":"insufficient_quota","type":"insufficient_quota","message":"{SECRET_CANARY}"}},"request_id":"{ERROR_HEADER_CANARY}"}}"#
    )
    .into_bytes();
    let response = ureq::http::Response::builder()
        .status(429)
        .header("Retry-After", "15")
        .header("x-provider-error-canary", ERROR_HEADER_CANARY)
        .body(ureq::Body::builder().reader(CountedBody {
            body,
            reads: reads.clone(),
            bytes_read: bytes_read.clone(),
            offset: 0,
        }))
        .unwrap();
    let mut ignore_chunks = |_: &[Vec<u8>]| {};
    let before = std::time::SystemTime::now();
    let raw = transport.read_response(Ok(response), Some(&openai_target_value), &mut ignore_chunks);
    let events = finish_response(raw).unwrap().normalize_for_request(
        &adapter,
        &empty_start_request("native-http-429"),
        &ModelAttemptId::new("native-http-429").unwrap(),
    );
    let after = std::time::SystemTime::now();

    assert!(reads.load(Ordering::SeqCst) > 0);
    assert!(bytes_read.load(Ordering::SeqCst) > 0);
    let serialized = format!("{events:?}");
    assert!(!serialized.contains(SECRET_CANARY));
    assert!(!serialized.contains(ERROR_HEADER_CANARY));
    let failure = match terminal(&events).cause() {
        Some(ProviderTerminalCause::Failure(error)) => error,
        cause => panic!("expected safe HTTP failure, got {cause:?}"),
    };
    assert_eq!(failure.class(), ProviderFailureClass::QuotaOrBilling);
    assert!(failure.message().contains("HTTP 429"));
    assert!(failure.message().contains("Retry-After time"));
    assert!(failure.message().contains("GMT"));
    let retry_time = failure
        .message()
        .split_once("rounded up to the second, is ")
        .and_then(|(_, tail)| tail.strip_suffix('.'))
        .map(|date| httpdate::parse_http_date(date).unwrap())
        .expect("Retry-After is normalized to an absolute HTTP date");
    assert!(
        retry_time >= before + Duration::from_secs(15),
        "retry deadline {retry_time:?} precedes the requested wait from {before:?}"
    );
    assert!(
        retry_time <= after + Duration::from_secs(16),
        "retry deadline {retry_time:?} exceeds the response window ending at {after:?}"
    );
    assert!(failure.message().contains("billing"));
    assert!(failure.retry_advice().is_none());

    let malformed_response = ureq::http::Response::builder()
        .status(429)
        .header("Retry-After", FIXED_RETRY_AFTER)
        .body(ureq::Body::builder().reader(io::Cursor::new(b"{malformed-json".to_vec())))
        .unwrap();
    let raw = transport.read_response(
        Ok(malformed_response),
        Some(&openai_target_value),
        &mut ignore_chunks,
    );
    let events = finish_response(raw).unwrap().normalize_for_request(
        &adapter,
        &empty_start_request("malformed-native-http-429"),
        &ModelAttemptId::new("malformed-native-http-429").unwrap(),
    );
    let failure = match terminal(&events).cause() {
        Some(ProviderTerminalCause::Failure(error)) => error,
        cause => panic!("expected safe HTTP failure, got {cause:?}"),
    };
    assert_eq!(failure.class(), ProviderFailureClass::RateLimit);
    assert!(failure.message().contains("HTTP 429"));
    assert!(
        failure
            .message()
            .contains(&format!("is {FIXED_RETRY_AFTER}."))
    );

    let mut oversized_body =
        br#"{"error":{"code":"credit_balance_exhausted"},"message":""}"#.to_vec();
    oversized_body.resize(MAX_HTTP_ERROR_BODY_BYTES + 1, b'x');
    let oversized_reads = Arc::new(AtomicUsize::new(0));
    let oversized_bytes_read = Arc::new(AtomicUsize::new(0));
    let response = ureq::http::Response::builder()
        .status(429)
        .body(ureq::Body::builder().reader(CountedBody {
            body: oversized_body,
            reads: oversized_reads,
            bytes_read: oversized_bytes_read.clone(),
            offset: 0,
        }))
        .unwrap();
    let raw = transport.read_response(Ok(response), Some(&openai_target_value), &mut ignore_chunks);
    let events = finish_response(raw).unwrap().normalize_for_request(
        &adapter,
        &empty_start_request("oversized-native-http-429"),
        &ModelAttemptId::new("oversized-native-http-429").unwrap(),
    );
    assert_eq!(
        oversized_bytes_read.load(Ordering::SeqCst),
        MAX_HTTP_ERROR_BODY_BYTES + 1
    );
    let failure = match terminal(&events).cause() {
        Some(ProviderTerminalCause::Failure(error)) => error,
        cause => panic!("expected safe HTTP failure, got {cause:?}"),
    };
    assert_eq!(failure.class(), ProviderFailureClass::RateLimit);
    assert!(failure.message().contains("HTTP 429"));
    assert!(!format!("{events:?}").contains("credit_balance_exhausted"));

    let unsupported_target = target(
        "deepseek",
        "chat_completions",
        "https://deepseek.test",
        "/v1",
        "fixture-model",
        "deepseek-chat-error",
    );
    let unsupported_reads = Arc::new(AtomicUsize::new(0));
    let unsupported_bytes_read = Arc::new(AtomicUsize::new(0));
    let response = ureq::http::Response::builder()
        .status(429)
        .body(ureq::Body::builder().reader(CountedBody {
            body: br#"{"error":{"code":"credit_balance_exhausted"}}"#.to_vec(),
            reads: unsupported_reads.clone(),
            bytes_read: unsupported_bytes_read,
            offset: 0,
        }))
        .unwrap();
    let raw = transport.read_response(Ok(response), Some(&unsupported_target), &mut ignore_chunks);
    assert_eq!(unsupported_reads.load(Ordering::SeqCst), 0);
    let adapter =
        ChatCompletionsAdapter::new(unsupported_target, ChatCompletionsDialect::DeepSeek).unwrap();
    let events = finish_response(raw).unwrap().normalize_for_request(
        &adapter,
        &empty_start_request("unsupported-provider-http-429"),
        &ModelAttemptId::new("unsupported-provider-http-429").unwrap(),
    );
    assert!(matches!(
        terminal(&events).cause(),
        Some(ProviderTerminalCause::Failure(error))
            if error.class() == ProviderFailureClass::RateLimit
    ));
}

#[test]
fn native_http_429_maps_only_exact_provider_quota_codes() {
    struct CountedResponseBody {
        bytes: Vec<u8>,
        reads: Arc<AtomicUsize>,
        bytes_read: Arc<AtomicUsize>,
        offset: usize,
    }

    impl io::Read for CountedResponseBody {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let remaining = &self.bytes[self.offset..];
            let count = remaining.len().min(buffer.len());
            buffer[..count].copy_from_slice(&remaining[..count]);
            self.offset += count;
            self.bytes_read.fetch_add(count, Ordering::SeqCst);
            Ok(count)
        }
    }

    let openai = openai_target();
    let anthropic = anthropic_target();
    let mut cases = [
        (deepseek_responses_target(), "credit_balance_exhausted"),
        (openai.clone(), "credit_balance_exhausted"),
        (openai.clone(), "organization_spend_limit_exceeded"),
        (openai.clone(), "project_spend_limit_exceeded"),
        (openai, "organization_usage_limit_exceeded"),
    ]
    .into_iter()
    .map(|(target, code)| {
        (
            target,
            format!(
                r#"{{"error":{{"code":"{code}","type":"{SECRET_CANARY}","message":"{SECRET_CANARY}"}},"request_id":"{ERROR_HEADER_CANARY}"}}"#
            ),
        )
    })
    .collect::<Vec<_>>();
    cases.push((
        anthropic,
        format!(
            r#"{{"type":"{SECRET_CANARY}","error":{{"type":"{SECRET_CANARY}","message":"{SECRET_CANARY}","details":{{"error_code":"enforced_spend_limit_reached"}}}},"request_id":"{ERROR_HEADER_CANARY}"}}"#
        ),
    ));

    for (index, (target, body)) in cases.into_iter().enumerate() {
        let adapter: Box<dyn NativeProviderAdapter> = match target.provider_kind().as_str() {
            "openai" | "deepseek" => Box::new(OpenAiResponsesAdapter::new(target.clone()).unwrap()),
            "anthropic" => Box::new(AnthropicMessagesAdapter::new(target.clone()).unwrap()),
            kind => panic!("unexpected test provider kind: {kind}"),
        };
        let transport = HttpTransport::for_test();
        let response = ureq::http::Response::builder()
            .status(429)
            .body(ureq::Body::builder().reader(io::Cursor::new(body.into_bytes())))
            .unwrap();
        let mut ignore_chunks = |_: &[Vec<u8>]| {};
        let raw = transport.read_response(Ok(response), Some(&target), &mut ignore_chunks);
        let attempt = format!("quota-http-429-{index}");
        let events = finish_response(raw).unwrap().normalize_for_request(
            adapter.as_ref(),
            &empty_start_request(&attempt),
            &ModelAttemptId::new(attempt).unwrap(),
        );
        let failure = match terminal(&events).cause() {
            Some(ProviderTerminalCause::Failure(error)) => error,
            cause => panic!("expected safe HTTP failure, got {cause:?}"),
        };
        assert_eq!(failure.class(), ProviderFailureClass::QuotaOrBilling);
        assert_eq!(failure.code(), "quota_or_billing");
        assert!(failure.retry_advice().is_none());
        assert!(failure.message().contains("HTTP 429"));
        assert!(failure.message().contains("billing"));
        assert!(failure.message().contains("spend limits"));
        let serialized = format!("{events:?}");
        assert!(!serialized.contains(SECRET_CANARY));
        assert!(!serialized.contains(ERROR_HEADER_CANARY));
        assert!(!serialized.contains("credit_balance_exhausted"));
        assert!(!serialized.contains("enforced_spend_limit_reached"));
    }

    let target = openai_target();
    let adapter = OpenAiResponsesAdapter::new(target.clone()).unwrap();
    for status in [400, 413, 422] {
        let reads = Arc::new(AtomicUsize::new(0));
        let bytes_read = Arc::new(AtomicUsize::new(0));
        let body = br#"{"error":{"code":"credit_balance_exhausted"}}"#;
        let response = ureq::http::Response::builder()
            .status(status)
            .body(ureq::Body::builder().reader(CountedResponseBody {
                bytes: body.to_vec(),
                reads: reads.clone(),
                bytes_read: bytes_read.clone(),
                offset: 0,
            }))
            .unwrap();
        let transport = HttpTransport::for_test();
        let raw = transport.read_response(Ok(response), Some(&target), &mut |_| {
            panic!("error body reached preview")
        });
        if status == 400 {
            assert_eq!(bytes_read.load(Ordering::SeqCst), body.len());
        } else {
            assert_eq!(reads.load(Ordering::SeqCst), 0);
        }
        let events = finish_response(raw).unwrap().normalize_for_request(
            &adapter,
            &empty_start_request("non-429-quota-body"),
            &ModelAttemptId::new("non-429-quota-body").unwrap(),
        );
        let failure = http_failure(&events);
        assert_eq!(failure.class(), ProviderFailureClass::InvalidRequest);
        assert!(failure.retry_advice().is_none());
        assert!(!format!("{events:?}").contains("credit_balance_exhausted"));
    }
}

#[test]
fn native_http_authentication_and_permission_statuses_have_distinct_safe_reasons() {
    let target = openai_target();
    let adapter = OpenAiResponsesAdapter::new(target).unwrap();
    let transport = HttpTransport::for_test();
    let mut messages = Vec::new();
    for status in [401, 403] {
        let response = ureq::http::Response::builder()
            .status(status)
            .body(ureq::Body::builder().reader(io::empty()))
            .unwrap();
        let mut ignore_chunks = |_: &[Vec<u8>]| {};
        let raw = transport.read_response(Ok(response), None, &mut ignore_chunks);
        let attempt = format!("native-http-{status}");
        let events = finish_response(raw).unwrap().normalize_for_request(
            &adapter,
            &empty_start_request(&attempt),
            &ModelAttemptId::new(attempt).unwrap(),
        );
        let failure = match terminal(&events).cause() {
            Some(ProviderTerminalCause::Failure(error)) => error,
            cause => panic!("expected safe HTTP failure, got {cause:?}"),
        };
        assert_eq!(failure.class(), ProviderFailureClass::Authentication);
        assert!(failure.message().contains(&format!("HTTP {status}")));
        messages.push(failure.message().to_owned());
    }
    assert!(messages[0].contains("authentication"));
    assert!(messages[1].contains("access was denied"));
    assert_ne!(messages[0], messages[1]);
}

#[test]
fn retry_after_http_dates_are_normalized_and_ambiguous_or_invalid_values_are_omitted() {
    use ureq::http::header::RETRY_AFTER;

    let mut headers = ureq::http::HeaderMap::new();
    let now = SystemTime::now();
    assert_eq!(normalized_retry_after(&headers, now), Ok(None));
    headers.insert(
        RETRY_AFTER,
        ureq::http::HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
    );
    assert_eq!(
        normalized_retry_after(&headers, now)
            .unwrap()
            .as_ref()
            .map(|deadline| deadline.utc.as_str()),
        Some("Wed, 21 Oct 2015 07:28:00 GMT")
    );
    for legacy in [
        "Wednesday, 21-Oct-15 07:28:00 GMT",
        "Wed Oct 21 07:28:00 2015",
    ] {
        headers.insert(RETRY_AFTER, ureq::http::HeaderValue::from_static(legacy));
        assert_eq!(
            normalized_retry_after(&headers, now)
                .unwrap()
                .as_ref()
                .map(|deadline| deadline.utc.as_str()),
            Some("Wed, 21 Oct 2015 07:28:00 GMT")
        );
    }

    for invalid in ["-1", "18446744073709551615", "not-a-date"] {
        headers.insert(
            RETRY_AFTER,
            ureq::http::HeaderValue::from_str(invalid).unwrap(),
        );
        assert_eq!(normalized_retry_after(&headers, now), Err(()), "{invalid}");
    }

    let now_seconds = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let beyond_httpdate_range = crate::common::HTTPDATE_MAX_UNIX_SECONDS - now_seconds + 3_600;
    assert!(
        now.checked_add(Duration::from_secs(beyond_httpdate_range))
            .is_some()
    );
    headers.insert(
        RETRY_AFTER,
        ureq::http::HeaderValue::from_str(&beyond_httpdate_range.to_string()).unwrap(),
    );
    assert_eq!(normalized_retry_after(&headers, now), Err(()));

    headers.insert(RETRY_AFTER, ureq::http::HeaderValue::from_static("1"));
    headers.append(
        RETRY_AFTER,
        ureq::http::HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
    );
    assert_eq!(normalized_retry_after(&headers, now), Err(()));
}

#[test]
fn retry_after_relative_deadline_and_display_use_the_same_rounded_time() {
    let mut headers = ureq::http::HeaderMap::new();
    headers.insert(
        ureq::http::header::RETRY_AFTER,
        ureq::http::HeaderValue::from_static("1"),
    );
    let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000) + Duration::from_nanos(123_456_789);
    let deadline = normalized_retry_after(&headers, now).unwrap().unwrap();
    assert_eq!(deadline.not_before_unix_ms, 1_800_000_002_000);
    assert_eq!(
        httpdate::parse_http_date(&deadline.utc).unwrap(),
        UNIX_EPOCH + Duration::from_millis(deadline.not_before_unix_ms)
    );
}

#[test]
fn native_ureq_errors_are_redacted_diagnostics_without_changing_unknown_outcome() {
    let target = openai_target();
    let adapter = OpenAiResponsesAdapter::new(target).unwrap();
    let transport = HttpTransport::for_test();
    let mut ignore_chunks = |_: &[Vec<u8>]| {};
    let cases = [
        (
            UreqError::HostNotFound,
            "https_transport.dns_resolution_failed",
        ),
        (
            UreqError::Timeout(ureq::Timeout::Resolve),
            "https_transport.dns_resolution_timeout",
        ),
        (
            UreqError::Timeout(ureq::Timeout::Connect),
            "https_transport.connection_timeout",
        ),
        (
            UreqError::Timeout(ureq::Timeout::RecvResponse),
            "https_transport.request_timeout",
        ),
        (
            UreqError::Io(io::Error::new(io::ErrorKind::TimedOut, SECRET_CANARY)),
            "https_transport.request_timeout",
        ),
        (UreqError::Tls(SECRET_CANARY), "https_transport.tls_failed"),
        (
            UreqError::Io(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                SECRET_CANARY,
            )),
            "https_transport.connection_failed",
        ),
        (
            UreqError::Io(io::Error::other(SECRET_CANARY)),
            "https_transport.failed",
        ),
    ];

    for (error, expected_code) in cases {
        let raw = transport.read_response(Err(error), None, &mut ignore_chunks);
        let events = finish_response(raw).unwrap().normalize_for_request(
            &adapter,
            &empty_start_request("native-ureq-error"),
            &ModelAttemptId::new("native-ureq-error").unwrap(),
        );
        let diagnostic = events.iter().find_map(|event| match event {
            ProviderEvent::DiagnosticObserved { diagnostic, .. } => Some(diagnostic.event_type()),
            _ => None,
        });
        assert_eq!(diagnostic, Some(expected_code));
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
        );
        assert_eq!(
            terminal(&events).cause(),
            Some(&ProviderTerminalCause::AbnormalEof)
        );
        assert!(!format!("{events:?}").contains(SECRET_CANARY));
        assert!(matches!(
            events.get(1),
            Some(ProviderEvent::TransportEnded { .. })
        ));
    }
}

mod dns_dispatch {
    use super::*;
    use ureq::unversioned::transport::{Buffers, ConnectionDetails, LazyBuffers, Transport};

    #[derive(Clone, Debug)]
    struct Endpoint {
        resolution_error: Option<fn() -> UreqError>,
        lookups: Arc<AtomicUsize>,
        cancel_on_lookup: Option<ProviderTransportCancellation>,
    }

    impl Resolver for Endpoint {
        fn resolve(
            &self,
            _: &ureq::http::Uri,
            _: &ureq::config::Config,
            _: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, UreqError> {
            self.lookups.fetch_add(1, Ordering::Relaxed);
            if let Some(cancellation) = &self.cancel_on_lookup {
                cancellation.cancel();
            }
            if let Some(error) = self.resolution_error {
                return Err(error());
            }
            let mut addresses = self.empty();
            addresses.push("127.0.0.1:443".parse().unwrap());
            Ok(addresses)
        }
    }

    impl Connector for Endpoint {
        type Out = ResponseTimeout;

        fn connect(
            &self,
            _: &ConnectionDetails<'_>,
            _: Option<()>,
        ) -> Result<Option<Self::Out>, UreqError> {
            assert!(
                self.resolution_error.is_none(),
                "DNS failure reached the connector"
            );
            Ok(Some(ResponseTimeout {
                buffers: LazyBuffers::new(8192, 8192),
                sent: 0,
            }))
        }
    }

    #[derive(Debug)]
    struct ResponseTimeout {
        buffers: LazyBuffers,
        sent: usize,
    }

    impl Transport for ResponseTimeout {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.buffers
        }

        fn transmit_output(&mut self, amount: usize, _: NextTimeout) -> Result<(), UreqError> {
            self.sent += amount;
            Ok(())
        }

        fn await_input(&mut self, _: NextTimeout) -> Result<bool, UreqError> {
            assert!(self.sent > 0);
            Err(UreqError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                SECRET_CANARY,
            )))
        }

        fn is_open(&mut self) -> bool {
            true
        }

        fn is_tls(&self) -> bool {
            true
        }
    }

    fn port(
        resolution_error: Option<fn() -> UreqError>,
        cancel_on_lookup: bool,
    ) -> (HttpProviderPort, Arc<AtomicUsize>) {
        let cancellation = ProviderTransportCancellation::default();
        let lookups = Arc::new(AtomicUsize::new(0));
        let endpoint = Endpoint {
            resolution_error,
            lookups: Arc::clone(&lookups),
            cancel_on_lookup: cancel_on_lookup.then(|| cancellation.clone()),
        };
        let transport = HttpTransport::with_parts(
            ProviderEndpointPolicy::Https,
            cancellation,
            endpoint.clone(),
            endpoint,
        );
        let workspace = WorkspaceId::new("dns-workspace").unwrap();
        let target = openai_target();
        let port = HttpProviderPort::new(
            workspace.clone(),
            target.clone(),
            Box::new(OpenAiResponsesAdapter::new(target.clone()).unwrap()),
            transport,
            WorkspaceEgressGrant::new(workspace, target.clone(), u64::MAX),
            Box::new(PlaceholderBroker::for_target(&target)),
        );
        (port, lookups)
    }

    fn send(
        resolution_error: Option<fn() -> UreqError>,
    ) -> Result<Vec<ProviderEvent>, codepursuit_core::RuntimePortError> {
        let (mut port, lookups) = port(resolution_error, false);
        let result = port.send_with_live(empty_start_request("dns-dispatch"), &mut |_| {
            panic!("unexpected preview before response headers")
        });
        assert_eq!(lookups.load(Ordering::Relaxed), 1);
        assert!(!format!("{result:?}").contains(SECRET_CANARY));
        result
    }

    fn assert_not_sent(error: fn() -> UreqError, reason: HttpTransportError) {
        let failure = send(Some(error)).expect_err("resolution failed before HTTP dispatch");
        assert_eq!(
            failure.kind(),
            &RuntimePortErrorKind::ProviderDispatchNotStarted
        );
        assert_eq!(failure.detail(), reason.to_string());
        assert!(!failure.detail().contains("openai.test"));
    }

    #[test]
    fn host_not_found_is_not_sent() {
        assert_not_sent(
            || UreqError::HostNotFound,
            HttpTransportError::DnsResolutionFailed,
        );
    }

    #[test]
    fn resolve_timeout_is_not_sent() {
        assert_not_sent(
            || UreqError::Timeout(ureq::Timeout::Resolve),
            HttpTransportError::DnsResolutionTimeout,
        );
    }

    #[test]
    fn resolver_io_error_is_not_sent() {
        assert_not_sent(
            || UreqError::Io(io::Error::other(SECRET_CANARY)),
            HttpTransportError::DnsResolutionFailed,
        );
        assert_not_sent(
            || UreqError::Io(io::Error::new(io::ErrorKind::TimedOut, SECRET_CANARY)),
            HttpTransportError::DnsResolutionTimeout,
        );
    }

    #[test]
    fn cancellation_during_lookup_keeps_local_abort() {
        let (mut port, lookups) = port(Some(|| UreqError::HostNotFound), true);
        let events = port.send(empty_start_request("dns-cancelled")).unwrap();
        assert_eq!(lookups.load(Ordering::Relaxed), 1);
        assert_eq!(
            terminal(&events).cause(),
            Some(&ProviderTerminalCause::LocalTransportAbort)
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderEvent::DiagnosticObserved { .. }))
        );
    }

    #[test]
    fn model_discovery_keeps_its_transport_error() {
        let (mut port, lookups) = port(Some(|| UreqError::HostNotFound), false);
        let error = port.list_models().unwrap_err();
        assert_eq!(lookups.load(Ordering::Relaxed), 1);
        assert_eq!(error.kind(), &RuntimePortErrorKind::Other);
        assert_eq!(
            error.detail(),
            HttpTransportError::ModelDiscoveryTransport.to_string()
        );
    }

    #[test]
    fn response_timeout_after_send_keeps_unknown_outcome() {
        let events = send(None).unwrap();
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
        );
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::DiagnosticObserved { diagnostic, .. }
                if diagnostic.event_type() == "https_transport.request_timeout"
        )));
    }
}

#[test]
fn partial_response_bytes_survive_a_body_read_error_and_only_safe_diagnostic_is_emitted() {
    struct PartialThenTimedOut {
        sent: bool,
    }

    impl io::Read for PartialThenTimedOut {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if !self.sent {
                self.sent = true;
                let partial = b"partial-response";
                buffer[..partial.len()].copy_from_slice(partial);
                return Ok(partial.len());
            }
            Err(io::Error::new(io::ErrorKind::TimedOut, SECRET_CANARY))
        }
    }

    let target = openai_target();
    let adapter = OpenAiResponsesAdapter::new(target).unwrap();
    let transport = HttpTransport::for_test();
    let response = ureq::http::Response::builder()
        .status(200)
        .body(ureq::Body::builder().reader(PartialThenTimedOut { sent: false }))
        .unwrap();
    let mut ignore_chunks = |_: &[Vec<u8>]| {};
    let raw = transport.read_response(Ok(response), None, &mut ignore_chunks);
    assert_eq!(raw.chunks.concat(), b"partial-response");
    let events = finish_response(raw).unwrap().normalize_for_request(
        &adapter,
        &empty_start_request("partial-read-error"),
        &ModelAttemptId::new("partial-read-error").unwrap(),
    );

    let diagnostic = events.iter().find_map(|event| match event {
        ProviderEvent::DiagnosticObserved { diagnostic, .. } => Some(diagnostic.event_type()),
        _ => None,
    });
    assert_eq!(diagnostic, Some("https_transport.response_read_timeout"));
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );
    assert_eq!(
        terminal(&events).cause(),
        Some(&ProviderTerminalCause::AbnormalEof)
    );
    assert!(!format!("{events:?}").contains(SECRET_CANARY));
}

#[test]
fn cancellation_suppresses_a_transport_diagnostic_and_keeps_local_abort_identity() {
    let target = openai_target();
    let adapter = OpenAiResponsesAdapter::new(target).unwrap();
    let transport = HttpTransport::for_test();
    transport.cancellation().cancel();
    let mut ignore_chunks = |_: &[Vec<u8>]| {};
    let raw = transport.read_response(Err(UreqError::Tls(SECRET_CANARY)), None, &mut ignore_chunks);
    let events = finish_response(raw).unwrap().normalize_for_request(
        &adapter,
        &empty_start_request("cancelled-transport-error"),
        &ModelAttemptId::new("cancelled-transport-error").unwrap(),
    );

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::DiagnosticObserved { .. }))
    );
    assert_eq!(
        terminal(&events).outcome(),
        codepursuit_core::ModelAttemptOutcome::OutcomeUnknown
    );
    assert_eq!(
        terminal(&events).cause(),
        Some(&ProviderTerminalCause::LocalTransportAbort)
    );
}

#[test]
fn live_snapshots_bypass_stateful_final_adapter_and_preserve_events() {
    let workspace_id = WorkspaceId::new("workspace-live").unwrap();
    let target = target(
        "custom",
        "chat_completions",
        "https://custom.test",
        "/v1",
        "fixture-model",
        "custom-destination",
    );
    let request = ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("live-attempt").unwrap(),
        context: ContextCompiler::default()
            .compile(ContextEpoch(1), &[])
            .unwrap(),
    };

    let (mut batch_port, batch_normalizations) = stateful_chat_port(&workspace_id, &target);
    let expected = ProviderPort::send(&mut batch_port, request.clone()).unwrap();
    assert_eq!(batch_normalizations.load(Ordering::Relaxed), 1);

    let (mut live_port, live_normalizations) = stateful_chat_port(&workspace_id, &target);
    let mut snapshots: Vec<ProviderLiveSignal> = Vec::new();
    let actual = live_port
        .send_with_live(request, &mut |signal| snapshots.push(signal))
        .unwrap();

    assert_eq!(actual, expected);
    assert_eq!(live_normalizations.load(Ordering::Relaxed), 1);
    assert_eq!(snapshots.len(), 4);
    assert!(snapshots.iter().all(|signal| {
        signal.assistant_text.is_empty()
            && signal.public_reasoning.is_empty()
            && signal.tool_calls.is_empty()
    }));
    assert!(
        snapshots
            .windows(2)
            .all(|signals| signals[1].response_bytes > signals[0].response_bytes)
    );
}

#[test]
fn builtin_chat_adapter_emits_incremental_live_snapshots() {
    let workspace_id = WorkspaceId::new("workspace-builtin-live").unwrap();
    let target = target(
        "custom",
        "chat_completions",
        "https://custom.test",
        "/v1",
        "fixture-model",
        "custom-destination",
    );
    let request = ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("builtin-live-attempt").unwrap(),
        context: ContextCompiler::default()
            .compile(ContextEpoch(1), &[])
            .unwrap(),
    };
    let adapter =
        ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::Custom).unwrap();
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(adapter),
        HttpTransport::with_fake(|request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["max_tokens"], 48_000);
            live_chat_response(request)
        }),
        WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), u64::MAX),
        Box::new(PlaceholderBroker::for_target(&target)),
    )
    .max_output_tokens(std::num::NonZeroU32::new(48_000));
    let mut snapshots: Vec<ProviderLiveSignal> = Vec::new();

    port.send_with_live(request, &mut |signal| snapshots.push(signal))
        .unwrap();

    assert_eq!(snapshots.len(), 4);
    assert_eq!(snapshots[0].assistant_text, "Hel");
    assert!(snapshots[0].tool_calls.is_empty());
    assert_eq!(snapshots[1].assistant_text, "Hello");
    assert_eq!(snapshots[1].tool_calls[0].name, "workspace.read");
    assert_eq!(snapshots[1].tool_calls[0].arguments, r#"{"path":"#);
    assert_eq!(snapshots[2].assistant_text, "Hello");
    assert_eq!(
        snapshots[2].tool_calls[0].arguments,
        r#"{"path":"README.md"}"#
    );
    assert_eq!(snapshots[3].assistant_text, "Hello");
    assert_eq!(
        snapshots[3].tool_calls[0].arguments,
        r#"{"path":"README.md"}"#
    );
    assert!(snapshots[3].response_bytes > snapshots[2].response_bytes);
}

#[test]
fn https_provider_port_restores_history_goal_tool_for_send_and_live_preview() {
    let workspace_id = WorkspaceId::new("workspace-history-goal-report").unwrap();
    let target = target(
        "deepseek",
        "chat_completions",
        "https://deepseek.test",
        "/v1",
        "fixture-model",
        "deepseek-history-goal-report",
    );
    let request = history_goal_report_request();
    let expected_names = vec![
        codepursuit_core::GOAL_REPORT_OPERATION.to_owned(),
        "agent_unknown_tool".to_owned(),
    ];
    let make_port = || {
        let adapter = ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::DeepSeek)
            .unwrap()
            .tools(vec![
                ProviderToolDefinition::new(
                    "workspace.read",
                    "Read a workspace file",
                    json!({
                        "type": "object"
                    }),
                )
                .unwrap(),
            ]);
        HttpProviderPort::new(
            workspace_id.clone(),
            target.clone(),
            Box::new(adapter),
            HttpTransport::with_fake(history_goal_report_chat_response),
            WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), u64::MAX),
            Box::new(PlaceholderBroker::for_target(&target)),
        )
    };
    let assert_final_events = |events: &[ProviderEvent]| {
        let names = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::ToolCallStarted { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(names, expected_names);
        let transport_ended = events
            .iter()
            .position(|event| matches!(event, ProviderEvent::TransportEnded { .. }))
            .expect("normalized response must include its transport end");
        let terminal = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    ProviderEvent::Terminal { terminal, .. }
                        if terminal.outcome() == codepursuit_core::ModelAttemptOutcome::Completed
                )
            })
            .expect("[DONE] and tool_calls finish reason must prove completion");
        assert!(transport_ended < terminal);
    };

    let mut batch_port = make_port();
    let batch_events = ProviderPort::send(&mut batch_port, request.clone()).unwrap();
    assert_final_events(&batch_events);

    let mut live_port = make_port();
    let mut snapshots = Vec::new();
    let live_events = live_port
        .send_with_live(request, &mut |signal| snapshots.push(signal))
        .unwrap();
    assert_final_events(&live_events);
    let preview = snapshots
        .iter()
        .find(|signal| signal.tool_calls.len() == expected_names.len())
        .expect("live preview must expose both response tool calls");
    assert_eq!(
        preview
            .tool_calls
            .iter()
            .map(|call| call.name.as_str())
            .collect::<Vec<_>>(),
        expected_names
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );
}

#[test]
fn anthropic_http_port_prompt_cache_encodes_usage_and_preserves_unsupported_failure() {
    let workspace_id = WorkspaceId::new("workspace-anthropic-cache").unwrap();
    let target = anthropic_target();
    let context = ContextCompiler::default()
        .compile(
            ContextEpoch(1),
            &[SemanticLedgerEntry::UserInputAccepted {
                turn_id: TurnId::new("anthropic-cache-turn").unwrap(),
                source: TurnInputSource::User,
                input: "Inspect the file".to_owned(),
                attachments: Vec::new(),
            }],
        )
        .unwrap();
    let request = ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("anthropic-cache-attempt").unwrap(),
        context,
    };
    let tool = ProviderToolDefinition::new(
        "read_file",
        "Read one file",
        json!({"type":"object", "properties":{"path":{"type":"string"}}}),
    )
    .unwrap();
    let mut baseline = None;

    for (cache, ttl, status, uncached, created, read) in [
        (None, None, 200, 23, 0, 0),
        (
            Some(AnthropicPromptCache::FiveMinutes),
            Some("5m"),
            200,
            17,
            6,
            0,
        ),
        (
            Some(AnthropicPromptCache::OneHour),
            Some("1h"),
            200,
            17,
            2,
            4,
        ),
        (
            Some(AnthropicPromptCache::FiveMinutes),
            Some("5m"),
            400,
            0,
            0,
            0,
        ),
    ] {
        let frames = [
            json!({"type":"message_start", "message":{
                "id":"anthropic-cache-response", "type":"message", "role":"assistant",
                "content":[], "model":"fixture-model", "stop_reason":null,
                "stop_sequence":null, "usage":{"input_tokens":uncached,
                    "cache_creation_input_tokens":created, "cache_read_input_tokens":read,
                    "output_tokens":0}
            }}),
            json!({"type":"content_block_start", "index":0,
                "content_block":{"type":"text", "text":""}}),
            json!({"type":"content_block_delta", "index":0,
                "delta":{"type":"text_delta", "text":"Done"}}),
            json!({"type":"content_block_stop", "index":0}),
            json!({"type":"message_delta", "delta":{"stop_reason":"end_turn"},
                "usage":{"output_tokens":8}}),
            json!({"type":"message_stop"}),
        ]
        .into_iter()
        .map(|frame| {
            format!(
                "event: {}\ndata: {frame}\n\n",
                frame["type"].as_str().unwrap()
            )
            .into_bytes()
        })
        .collect::<Vec<_>>();
        let captures = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = Arc::clone(&captures);
        let transport = HttpTransport::with_fake(move |request| {
            assert_eq!(request.method, "POST");
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            observed.lock().unwrap().push(body);
            let _ = fixed_request(request);
            if status == 400 {
                raw_response(400, vec![br#"{"type":"error","error":{"type":"invalid_request_error","message":"Unsupported cache_control"}}"#.to_vec()])
            } else {
                raw_response(200, frames.clone())
            }
        });
        let adapter = AnthropicMessagesAdapter::new(target.clone())
            .unwrap()
            .tools(vec![tool.clone()])
            .prompt_cache(cache);
        let (broker, leases) = counting_broker(&target);
        let mut port = HttpProviderPort::new(
            workspace_id.clone(),
            target.clone(),
            Box::new(adapter),
            transport,
            WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), u64::MAX),
            Box::new(broker),
        );
        let events = ProviderPort::send(&mut port, request.clone()).unwrap();
        let captures = captures.lock().unwrap();
        assert_eq!(captures.len(), 1, "{ttl:?}, HTTP {status}");
        assert_eq!(leases.load(Ordering::SeqCst), 1);
        let mut body = captures[0].clone();
        assert_eq!(
            body.as_object_mut().unwrap().remove("cache_control"),
            ttl.map(|ttl| json!({"type":"ephemeral", "ttl":ttl}))
        );
        if let Some(baseline) = &baseline {
            assert_eq!(&body, baseline);
        } else {
            assert_eq!(
                body["messages"][0]["content"][0]["text"],
                "Inspect the file"
            );
            assert_eq!(body["tools"][0]["name"], "read_file");
            baseline = Some(body);
        }

        if status == 400 {
            let Some(ProviderTerminalCause::Failure(error)) = terminal(&events).cause() else {
                panic!("unsupported cache control must remain a Provider failure");
            };
            assert_eq!(error.class(), ProviderFailureClass::InvalidRequest);
            assert_eq!(error.message(), "Provider rejected the request (HTTP 400).");
            assert!(!events.iter().any(|event| matches!(
                event,
                ProviderEvent::UsageObserved { .. }
                    | ProviderEvent::AssistantProposalAccepted { .. }
            )));
        } else {
            assert_eq!(
                terminal(&events).outcome(),
                codepursuit_core::ModelAttemptOutcome::Completed
            );
            let usage = events
                .iter()
                .find_map(|event| match event {
                    ProviderEvent::UsageObserved { usage, .. } => Some(usage),
                    _ => None,
                })
                .expect("successful Messages response must report usage");
            assert_eq!(usage.input_tokens(), Some(23));
            assert_eq!(usage.cached_input_tokens(), Some(read));
            assert_eq!(usage.cache_creation_input_tokens(), Some(created));
            assert_eq!(usage.output_tokens(), Some(8));
            assert_eq!(usage.total_tokens(), Some(31));
        }
    }
}

#[test]
fn builtin_anthropic_adapter_emits_incremental_live_snapshots_and_keeps_terminal_proof_canonical() {
    let workspace_id = WorkspaceId::new("workspace-anthropic-live").unwrap();
    let target = anthropic_target();
    let request = ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("anthropic-live-attempt").unwrap(),
        context: ContextCompiler::default()
            .compile(ContextEpoch(1), &[])
            .unwrap(),
    };
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(AnthropicMessagesAdapter::new(target.clone()).unwrap()),
        HttpTransport::with_fake(live_anthropic_response),
        WorkspaceEgressGrant::new(workspace_id, target.clone(), u64::MAX),
        Box::new(PlaceholderBroker::for_target(&target)),
    );
    let mut snapshots = Vec::new();

    let events = port
        .send_with_live(request, &mut |signal| snapshots.push(signal))
        .unwrap();

    assert!(
        events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::Terminal { terminal, .. }
            if terminal.outcome() == codepursuit_core::ModelAttemptOutcome::Completed
    )));
    assert!(
        snapshots
            .iter()
            .any(|signal| signal.assistant_text == "Hel")
    );
    assert!(
        snapshots
            .iter()
            .any(|signal| signal.assistant_text == "Hello")
    );
    assert!(
        !snapshots
            .iter()
            .any(|signal| signal.assistant_text.contains("HelHel"))
    );
    assert!(snapshots.iter().all(|signal| {
        signal.public_reasoning.is_empty()
            && signal.tool_calls.is_empty()
            && !format!("{signal:?}").contains("private")
    }));
    assert!(
        snapshots
            .windows(2)
            .all(|signals| signals[1].response_bytes > signals[0].response_bytes)
    );
}

#[test]
fn extended_probe_requests_encrypted_reasoning_only_on_the_first_openai_request() {
    for target in [openai_target(), deepseek_responses_target()] {
        let (broker, leases) = counting_broker(&target);
        let workspace = WorkspaceId::new("probe").unwrap();
        let request = ProviderRequest::Start {
            attempt_id: ModelAttemptId::new("probe").unwrap(),
            context: ContextCompiler::default()
                .compile(ContextEpoch(1), &[])
                .unwrap(),
        };
        let (send, received) = mpsc::channel();
        let mut port = HttpProviderPort::new(
            workspace.clone(),
            target.clone(),
            Box::new(OpenAiResponsesAdapter::new(target.clone()).unwrap()),
            HttpTransport::with_fake(move |wire| {
                send.send(serde_json::from_slice::<serde_json::Value>(&wire.body).unwrap())
                    .unwrap();
                raw_response(200, vec![])
            }),
            WorkspaceEgressGrant::new(workspace, target.clone(), u64::MAX),
            Box::new(broker),
        );
        port.send_with_live(request.clone(), &mut |_| {}).unwrap();
        port.send_extended_probe(request.clone(), &mut |_| {})
            .unwrap();
        port.send(request.clone()).unwrap();
        let rejected = port.send_native_probe(request).unwrap_err();
        assert_eq!(
            rejected.kind(),
            &RuntimePortErrorKind::ProviderDispatchNotStarted
        );
        let bodies: Vec<_> = received.try_iter().collect();
        assert_eq!(bodies.len(), 3);
        assert_eq!(leases.load(Ordering::Relaxed), 3);
        assert_eq!(bodies[0], bodies[2]);
        assert!(bodies[0].get("include").is_none());
        let mut expected = bodies[0].clone();
        if target.provider_kind().as_str() == "openai" {
            expected["include"] = json!(["reasoning.encrypted_content"]);
        }
        assert_eq!(bodies[1], expected);
    }
}

#[test]
fn builtin_openai_adapter_emits_incremental_live_snapshots_and_keeps_terminal_proof_canonical() {
    let workspace_id = WorkspaceId::new("workspace-openai-live").unwrap();
    let target = openai_target();
    let request = ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("openai-live-attempt").unwrap(),
        context: ContextCompiler::default()
            .compile(ContextEpoch(1), &[])
            .unwrap(),
    };
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(OpenAiResponsesAdapter::new(target.clone()).unwrap()),
        HttpTransport::with_fake(live_openai_response),
        WorkspaceEgressGrant::new(workspace_id, target.clone(), u64::MAX),
        Box::new(PlaceholderBroker::for_target(&target)),
    );
    let mut snapshots = Vec::new();

    let events = port
        .send_with_live(request, &mut |signal| snapshots.push(signal))
        .unwrap();

    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::AssistantProposalAccepted { tool_call_ids, .. }
            if tool_call_ids == &[codepursuit_protocol::ToolCallId::new("live-openai-call").unwrap()]
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::Terminal { terminal, .. }
            if terminal.outcome() == codepursuit_core::ModelAttemptOutcome::Completed
    )));
    assert!(
        snapshots
            .iter()
            .any(|signal| signal.assistant_text == "Hel")
    );
    assert!(snapshots.iter().any(|signal| {
        signal.tool_calls.iter().any(|tool| {
            tool.tool_call_id.as_str() == "live-openai-call"
                && tool.arguments == r#"{"path":"README.md"}"#
        })
    }));
    assert!(snapshots.iter().all(|signal| {
        !signal.assistant_text.contains("HelHel")
            && signal.public_reasoning.is_empty()
            && !format!("{signal:?}").contains("live-openai-response")
    }));
    assert!(
        snapshots
            .windows(2)
            .all(|signals| signals[1].response_bytes > signals[0].response_bytes)
    );
}

#[test]
fn gemini_long_decode_single_hop_control_observation_recorded() {
    let workspace_id = WorkspaceId::new("workspace-gemini-long-decode-control").unwrap();
    let target = target(
        "gemini",
        "generate_content",
        "https://gemini.test",
        "/v1beta",
        "gemini-4-carbon",
        "gemini-long-decode-control-destination",
    );
    let attempt_id = ModelAttemptId::new("gemini-long-decode-control").unwrap();
    let request = ProviderRequest::Start {
        attempt_id: attempt_id.clone(),
        context: ContextCompiler::default()
            .with_agent_instruction("Be brief.")
            .unwrap()
            .compile(
                ContextEpoch(1),
                &[SemanticLedgerEntry::UserInputAccepted {
                    turn_id: TurnId::new("gemini-long-decode-control-turn").unwrap(),
                    source: TurnInputSource::User,
                    input: "Say hello.".to_owned(),
                    attachments: Vec::new(),
                }],
            )
            .unwrap(),
    };
    let expected_body = json!({
        "contents": [{"role": "user", "parts": [{"text": "Say hello."}]}],
        "systemInstruction": {"parts": [{"text": "Be brief."}]},
        "tools": [{"functionDeclarations": [{
            "name": "control_probe", "description": "Probe",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
        }]}],
        "generationConfig": {"maxOutputTokens": 262144}
    });

    // Record current single-hop behavior with synthetic per-hop usage, including hidden thinking.
    for (case, finish_reason, part, token, candidate_tokens, thought_tokens) in [
        ("stop_text", "STOP", json!({"text": "A B"}), None, 2, 1),
        (
            "continuation_text",
            "CONTINUATION",
            json!({"text": "A B"}),
            Some("synthetic-text-token"),
            2,
            65534,
        ),
        (
            "continuation_thought_only",
            "CONTINUATION",
            json!({"text": "hmm", "thought": true}),
            Some("synthetic-thought-token"),
            0,
            65536,
        ),
        (
            "max_tokens_with_token",
            "MAX_TOKENS",
            json!({"text": "A B"}),
            Some("synthetic-limit-token"),
            2,
            262142,
        ),
    ] {
        let mut candidate = json!({
            "index": 0,
            "content": {"role": "model", "parts": [part.clone()]},
            "finishReason": finish_reason
        });
        if let Some(token) = token {
            candidate["continuationToken"] = json!(token);
        }
        let response = json!({
            "responseId": "gemini-long-decode-control-response",
            "candidates": [candidate],
            "usageMetadata": {
                "promptTokenCount": 3,
                "candidatesTokenCount": candidate_tokens,
                "thoughtsTokenCount": thought_tokens,
                "totalTokenCount": 3 + candidate_tokens + thought_tokens
            }
        });
        let frame = format!("data: {response}\n\n").into_bytes();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let fake_requests = Arc::clone(&requests);
        let transport = HttpTransport::with_fake(move |request| {
            let mut requests = fake_requests.lock().unwrap();
            requests.push(json!({
                "method": request.method,
                "url": request.url.as_str(),
                "alt": query(&request, "alt"),
                "body": serde_json::from_slice::<serde_json::Value>(&request.body).unwrap()
            }));
            assert_eq!(requests.len(), 1, "{case}: unexpected second request");
            raw_response(200, vec![frame.clone()])
        });
        let adapter = GeminiGenerateContentAdapter::new(target.clone())
            .unwrap()
            .tools(vec![
                ProviderToolDefinition::new(
                    "control_probe",
                    "Probe",
                    json!({"type": "object", "properties": {"path": {"type": "string"}}}),
                )
                .unwrap(),
            ]);
        let mut port = HttpProviderPort::new(
            workspace_id.clone(),
            target.clone(),
            Box::new(adapter),
            transport,
            WorkspaceEgressGrant::new(workspace_id.clone(), target.clone(), u64::MAX),
            Box::new(PlaceholderBroker::for_target(&target)),
        )
        .max_output_tokens(std::num::NonZeroU32::new(262144));

        let events = ProviderPort::send(&mut port, request.clone()).unwrap();
        let requests = requests.lock().unwrap().clone();
        let event_kinds = events
            .iter()
            .map(|event| match event {
                ProviderEvent::AssistantItemStarted { .. } => "AssistantItemStarted",
                ProviderEvent::AssistantTextDelta { .. } => "AssistantTextDelta",
                ProviderEvent::PublicReasoningDelta { .. } => "PublicReasoningDelta",
                ProviderEvent::AssistantContinuation { .. } => "AssistantContinuation",
                ProviderEvent::ToolCallStarted { .. } => "ToolCallStarted",
                ProviderEvent::ToolArgumentsDelta { .. } => "ToolArgumentsDelta",
                ProviderEvent::ToolCallFinalized { .. } => "ToolCallFinalized",
                ProviderEvent::AssistantProposalAccepted { .. } => "AssistantProposalAccepted",
                ProviderEvent::AssistantItemFinalized { .. } => "AssistantItemFinalized",
                ProviderEvent::AssistantCommentaryFinalized { .. } => {
                    "AssistantCommentaryFinalized"
                }
                ProviderEvent::UsageObserved { .. } => "UsageObserved",
                ProviderEvent::DiagnosticObserved { .. } => "DiagnosticObserved",
                ProviderEvent::ContinuationOffered { .. } => "ContinuationOffered",
                ProviderEvent::TransportEnded { .. } => "TransportEnded",
                ProviderEvent::Terminal { .. } => "Terminal",
            })
            .collect::<Vec<_>>();
        let text_deltas = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let accepted = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::AssistantProposalAccepted {
                    assistant_item_ids,
                    tool_call_ids,
                    ..
                } => Some(json!({
                    "assistant_item_ids": assistant_item_ids
                        .iter()
                        .map(|id| id.as_str())
                        .collect::<Vec<_>>(),
                    "tool_call_ids": tool_call_ids.iter().map(|id| id.as_str()).collect::<Vec<_>>()
                })),
                _ => None,
            })
            .collect::<Vec<_>>();
        let native_carriers = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::AssistantContinuation { continuation, .. } => {
                    Some(serde_json::from_str::<serde_json::Value>(continuation.as_str()).unwrap())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let usage = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::UsageObserved { usage, .. } => Some(json!({
                    "source": format!("{:?}", usage.source()),
                    "finality": format!("{:?}", usage.finality()),
                    "input_tokens": usage.input_tokens(),
                    "output_tokens": usage.output_tokens(),
                    "cached_input_tokens": usage.cached_input_tokens(),
                    "reasoning_tokens": usage.reasoning_tokens(),
                    "total_tokens": usage.total_tokens()
                })),
                _ => None,
            })
            .collect::<Vec<_>>();
        let terminal = terminal(&events);
        let cause = match terminal.cause() {
            None => json!(null),
            Some(ProviderTerminalCause::Incomplete(reason)) => {
                json!({"kind": "Incomplete", "reason": reason.as_str()})
            }
            Some(ProviderTerminalCause::Failure(error)) => json!({
                "kind": "Failure", "class": format!("{:?}", error.class()),
                "code": error.code(), "message": error.message()
            }),
            Some(other) => json!({"kind": "Other", "detail": format!("{other:?}")}),
        };
        let terminal_fact = json!({"outcome": format!("{:?}", terminal.outcome()), "cause": cause});
        println!(
            "gemini_long_decode_control {}",
            json!({
                "classification": "observation_recorded", "case": case,
                "response": response, "request_count": requests.len(), "requests": &requests,
                "terminal": &terminal_fact, "usage": &usage, "event_kinds": &event_kinds,
                "text_deltas": &text_deltas, "accepted": &accepted,
                "native_carriers": &native_carriers
            })
        );

        assert_eq!(
            requests,
            vec![json!({
                "method": "POST",
                "url": "https://gemini.test/v1beta/models/gemini-4-carbon:streamGenerateContent",
                "alt": "sse",
                "body": &expected_body
            })],
            "{case}"
        );
        assert!(events.iter().all(|event| event.attempt_id() == &attempt_id));
        let expected_item_id = "gemini-long-decode-control-assistant";
        assert!(events.iter().all(|event| match event {
            ProviderEvent::AssistantItemStarted {
                assistant_item_id, ..
            }
            | ProviderEvent::AssistantTextDelta {
                assistant_item_id, ..
            }
            | ProviderEvent::AssistantContinuation {
                assistant_item_id, ..
            }
            | ProviderEvent::AssistantItemFinalized {
                assistant_item_id, ..
            } => {
                assistant_item_id.as_str() == expected_item_id
            }
            _ => true,
        }));
        assert_eq!(
            usage,
            vec![json!({
                "source": "ProviderReported", "finality": "Final", "input_tokens": 3,
                "output_tokens": candidate_tokens + thought_tokens, "cached_input_tokens": null,
                "reasoning_tokens": thought_tokens,
                "total_tokens": 3 + candidate_tokens + thought_tokens
            })],
            "{case}"
        );
        let expected_terminal = match finish_reason {
            "STOP" => json!({"outcome": "Completed", "cause": null}),
            "CONTINUATION" => json!({"outcome": "Incomplete", "cause": {
                "kind": "Incomplete", "reason": "Gemini response requires continuation"
            }}),
            "MAX_TOKENS" => json!({"outcome": "Incomplete", "cause": {
                "kind": "Incomplete", "reason": "Gemini response reached its token limit"
            }}),
            _ => unreachable!(),
        };
        assert_eq!(terminal_fact, expected_terminal, "{case}");
        let mut expected_kinds = vec!["AssistantItemStarted"];
        if case != "continuation_thought_only" {
            expected_kinds.push("AssistantTextDelta");
        }
        expected_kinds.push("UsageObserved");
        if finish_reason == "STOP" {
            expected_kinds.extend([
                "AssistantContinuation",
                "AssistantItemFinalized",
                "AssistantProposalAccepted",
            ]);
        }
        if finish_reason == "CONTINUATION" {
            expected_kinds.push("ContinuationOffered");
        }
        expected_kinds.extend(["TransportEnded", "Terminal"]);
        assert_eq!(event_kinds, expected_kinds, "{case}");
        let expected_text = if case == "continuation_thought_only" {
            Vec::new()
        } else {
            vec![part["text"].as_str().unwrap()]
        };
        assert_eq!(text_deltas, expected_text, "{case}");
        let expected_accepted = if finish_reason == "STOP" {
            vec![json!({"assistant_item_ids": [expected_item_id], "tool_call_ids": []})]
        } else {
            Vec::new()
        };
        assert_eq!(accepted, expected_accepted, "{case}");
        let expected_carriers = if finish_reason == "STOP" {
            vec![json!({
                "schema": "skein.gemini.generate_content.parts.v1",
                "attemptId": attempt_id.as_str(), "parts": [part], "toolCalls": []
            })]
        } else {
            Vec::new()
        };
        assert_eq!(native_carriers, expected_carriers, "{case}");
    }
}

fn gemini_long_decode_frame(
    response_id: &str,
    reason: &str,
    parts: serde_json::Value,
    token: Option<&str>,
    usage: Option<serde_json::Value>,
) -> Vec<u8> {
    let mut response = json!({
        "responseId": response_id,
        "candidates": [{
            "index": 0,
            "content": {"role": "model", "parts": parts},
            "finishReason": reason
        }]
    });
    if let Some(token) = token {
        response["candidates"][0]["continuationToken"] = json!(token);
    }
    if let Some(usage) = usage {
        response["usageMetadata"] = usage;
    }
    format!("data: {response}\n\n").into_bytes()
}

fn gemini_long_decode_offer(
    events: &[ProviderEvent],
) -> codepursuit_core::ProviderContinuationOffer {
    events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::ContinuationOffered { offer, .. } => Some(offer.clone()),
            _ => None,
        })
        .expect("a continuation must be offered")
}

fn gemini_long_decode_normalize(
    adapter: &GeminiGenerateContentAdapter,
    target: &ProviderTargetV1,
    request: &ProviderRequest,
    limit: u32,
    frame: Vec<u8>,
) -> Vec<ProviderEvent> {
    let encoded = adapter
        .encode_request(request, std::num::NonZeroU32::new(limit))
        .unwrap();
    adapter.normalize_for_encoded_request(
        request,
        &encoded,
        target,
        request.attempt_id(),
        &[frame],
        NativeTransportEnd::CleanEof,
    )
}

#[test]
fn gemini_long_decode_preserves_wire_request_across_503_and_merges_raw_parts() {
    let workspace = WorkspaceId::new("gemini-multi-hop-workspace").unwrap();
    let target = gemini_target();
    let first_parts = json!([
        {"text": "first "},
        {"text": "private thought", "thought": true, "thoughtSignature": "thought-signature"},
        {"functionCall": {"id": "wire-call", "name": "workspace_read", "args": {"path": "a"}},
         "thoughtSignature": "call-signature"}
    ]);
    let last_parts = json!([{"text": "last"}]);
    let first_frame = gemini_long_decode_frame(
        "remote-first",
        "CONTINUATION",
        first_parts.clone(),
        Some("opaque-token"),
        Some(json!({"promptTokenCount": 3, "candidatesTokenCount": 1,
                    "thoughtsTokenCount": 3, "totalTokenCount": 7})),
    );
    let last_frame = gemini_long_decode_frame(
        "remote-last",
        "STOP",
        last_parts.clone(),
        None,
        Some(json!({"promptTokenCount": 5, "candidatesTokenCount": 2, "totalTokenCount": 7})),
    );
    let seen = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
    let recorded = Arc::clone(&seen);
    let transport = HttpTransport::with_fake(move |request| {
        let mut recorded = recorded.lock().unwrap();
        recorded.push(request.body);
        match recorded.len() {
            1 => raw_response(200, vec![first_frame.clone()]),
            2 => raw_response(503, Vec::new()),
            3 => raw_response(200, vec![last_frame.clone()]),
            _ => panic!("unexpected extra HTTP exchange"),
        }
    });
    let adapter = GeminiGenerateContentAdapter::new(target.clone())
        .unwrap()
        .tools(vec![
            ProviderToolDefinition::new("workspace.read", "Read", json!({"type": "object"}))
                .unwrap(),
        ]);
    let (broker, _) = counting_broker(&target);
    let mut port = HttpProviderPort::new(
        workspace.clone(),
        target.clone(),
        Box::new(adapter),
        transport,
        WorkspaceEgressGrant::new(workspace, target.clone(), u64::MAX),
        Box::new(broker),
    )
    .max_output_tokens(std::num::NonZeroU32::new(262_144));

    let first = port.send(empty_start_request("hop-first")).unwrap();
    assert_eq!(
        terminal(&first).outcome(),
        codepursuit_core::ModelAttemptOutcome::Incomplete
    );
    assert!(
        !first
            .iter()
            .any(|event| matches!(event, ProviderEvent::ToolCallStarted { .. }))
    );
    let offer = gemini_long_decode_offer(&first);
    let input = offer
        .original_input
        .expect("only the first offer has an input");
    assert!(!format!("{input:?} {:?}", offer.checkpoint).contains("opaque-token"));
    let retry_request = |attempt: &str| ProviderRequest::NativeContinuation {
        attempt_id: ModelAttemptId::new(attempt).unwrap(),
        original_input: input.clone(),
        checkpoints: vec![offer.checkpoint.clone()],
    };
    let retry = port.send(retry_request("hop-rejected")).unwrap();
    assert_eq!(
        terminal(&retry).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(
        !retry
            .iter()
            .any(|event| matches!(event, ProviderEvent::ContinuationOffered { .. }))
    );
    let final_events = port.send(retry_request("hop-final")).unwrap();
    assert_eq!(
        terminal(&final_events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Completed
    );
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert_eq!(bodies[1], bodies[2]);
    let mut without_token = bodies[1].clone();
    let suffix = b",\"continuationToken\":\"opaque-token\"}";
    assert!(without_token.ends_with(suffix));
    without_token.truncate(without_token.len() - suffix.len());
    without_token.push(b'}');
    assert_eq!(without_token, bodies[0]);

    let text = final_events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::AssistantTextDelta { fragment, .. } => Some(fragment.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert_eq!(text, "first last");
    let canonical_id = final_events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::ToolCallStarted {
                tool_call_id, name, ..
            } if name == "workspace.read" => Some(tool_call_id),
            _ => None,
        })
        .expect("the original wire name must resolve through the original map");
    assert!(canonical_id.as_str().starts_with("gemini-hop-final-"));
    assert_ne!(canonical_id.as_str(), "wire-call");
    let carrier = final_events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::AssistantContinuation { continuation, .. } => {
                Some(serde_json::from_str::<serde_json::Value>(continuation.as_str()).unwrap())
            }
            _ => None,
        })
        .unwrap();
    let mut expected_parts = first_parts.as_array().unwrap().clone();
    expected_parts.extend(last_parts.as_array().unwrap().iter().cloned());
    assert_eq!(carrier["parts"], json!(expected_parts));
    assert_eq!(
        carrier["toolCalls"][0]["canonicalId"],
        canonical_id.as_str()
    );
    let usages = final_events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::UsageObserved { usage, .. } => Some(usage),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(usages.len(), 1);
    assert_eq!(usages[0].output_tokens(), Some(2));
}

#[test]
fn gemini_long_decode_requires_progress_and_original_remaining_output() {
    let target = gemini_target();
    let adapter = GeminiGenerateContentAdapter::new(target.clone()).unwrap();
    let start = empty_start_request("progress-first");
    let frame = |token: Option<&str>, output: Option<u64>| {
        gemini_long_decode_frame(
            "progress-response",
            "CONTINUATION",
            json!([{"text":"thinking", "thought":true}]),
            token,
            output.map(|output| json!({"candidatesTokenCount":output})),
        )
    };
    let first =
        gemini_long_decode_normalize(&adapter, &target, &start, 70_000, frame(Some("a"), Some(2)));
    let first_offer = gemini_long_decode_offer(&first);
    let input = first_offer.original_input.unwrap();
    let next = |attempt: &str,
                checkpoints: Vec<codepursuit_core::ProviderContinuationCheckpoint>| {
        ProviderRequest::NativeContinuation {
            attempt_id: ModelAttemptId::new(attempt).unwrap(),
            original_input: input.clone(),
            checkpoints,
        }
    };
    let second_request = next("progress-second", vec![first_offer.checkpoint.clone()]);
    let second = gemini_long_decode_normalize(
        &adapter,
        &target,
        &second_request,
        1,
        frame(Some("b"), Some(3)),
    );
    let second_offer = gemini_long_decode_offer(&second);
    assert!(second_offer.original_input.is_none());
    let third_request = next(
        "progress-third",
        vec![first_offer.checkpoint, second_offer.checkpoint],
    );
    for (token, output) in [
        (Some("a"), Some(4)),
        (Some("b"), Some(4)),
        (Some("c"), None),
        (Some("c"), Some(0)),
        (Some("c"), Some(69_995)),
        (None, Some(4)),
    ] {
        let events = gemini_long_decode_normalize(
            &adapter,
            &target,
            &third_request,
            1,
            frame(token, output),
        );
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Incomplete
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderEvent::ContinuationOffered { .. }))
        );
        if output.is_some() {
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, ProviderEvent::UsageObserved { .. }))
            );
        }
    }
    let threshold =
        gemini_long_decode_normalize(&adapter, &target, &start, 65_536, frame(Some("a"), Some(2)));
    assert_eq!(
        terminal(&threshold).outcome(),
        codepursuit_core::ModelAttemptOutcome::Incomplete
    );
    assert!(
        !threshold
            .iter()
            .any(|event| matches!(event, ProviderEvent::ContinuationOffered { .. }))
    );
}

#[test]
fn gemini_long_decode_rejects_repeated_wire_id_before_rebinding() {
    let target = gemini_target();
    let adapter = GeminiGenerateContentAdapter::new(target.clone()).unwrap();
    let call = json!({"functionCall":{"id":"duplicate", "name":"tool", "args":{}}});
    let first = gemini_long_decode_normalize(
        &adapter,
        &target,
        &empty_start_request("duplicate-first"),
        70_000,
        gemini_long_decode_frame(
            "duplicate-1",
            "CONTINUATION",
            json!([call.clone()]),
            Some("a"),
            Some(json!({"candidatesTokenCount":1})),
        ),
    );
    let offer = gemini_long_decode_offer(&first);
    let second = ProviderRequest::NativeContinuation {
        attempt_id: ModelAttemptId::new("duplicate-final").unwrap(),
        original_input: offer.original_input.unwrap(),
        checkpoints: vec![offer.checkpoint],
    };
    let final_events = gemini_long_decode_normalize(
        &adapter,
        &target,
        &second,
        70_000,
        gemini_long_decode_frame(
            "duplicate-2",
            "STOP",
            json!([call]),
            None,
            Some(json!({"candidatesTokenCount":1})),
        ),
    );
    assert_eq!(
        terminal(&final_events).outcome(),
        codepursuit_core::ModelAttemptOutcome::Failed
    );
    assert!(
        final_events
            .iter()
            .any(|event| matches!(event, ProviderEvent::UsageObserved { .. }))
    );
    assert!(
        !final_events
            .iter()
            .any(|event| matches!(event, ProviderEvent::AssistantProposalAccepted { .. }))
    );
}

#[test]
fn gemini_long_decode_merged_parts_reach_runtime_capacity_rejections() {
    use codepursuit_core::{
        AuthorizationDecision, ModelAttemptOutcome, ResponseRejection, RuntimeDriver,
        RuntimeProgress, RuntimeStep, SessionState, TurnTerminalState,
    };
    use codepursuit_protocol::{ApprovalDecision, SessionId, TimestampSource};
    use codepursuit_testkit::{
        DeterministicClock, DeterministicIds, FakeJournal, FakeToolPlanner, RecordingAuthorizer,
        ScriptedApproval,
    };

    for replay_capacity in [false, true] {
        let target = gemini_target();
        let adapter = GeminiGenerateContentAdapter::new(target.clone()).unwrap();
        let mut journal = FakeJournal::new(
            SessionState::new(SessionId::new("gemini-capacity-session").unwrap()),
            DeterministicClock::new(
                1_000,
                1,
                TimestampSource::new("gemini-capacity-clock").unwrap(),
            )
            .unwrap(),
            DeterministicIds::new("gemini-capacity-journal").unwrap(),
        );
        let mut driver = RuntimeDriver::default();
        let mut ids = DeterministicIds::new("gemini-capacity").unwrap();
        let mut planner = FakeToolPlanner::ordered("unused", "{}", vec![], vec![], vec![]);
        let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
        let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
        let RuntimeStep::ProviderDispatch {
            attempt_id: first_attempt,
            request: first_request,
        } = driver
            .start_turn_step(
                &mut journal,
                &mut ids,
                TurnId::new("gemini-capacity-turn").unwrap(),
                "respond",
            )
            .unwrap()
        else {
            panic!("a new turn must dispatch the first request");
        };
        let first_part = if replay_capacity {
            json!({"text": "a".repeat(131_072), "thought": true})
        } else {
            json!({"text": "a".repeat(32_768)})
        };
        let first_events = gemini_long_decode_normalize(
            &adapter,
            &target,
            &first_request,
            70_000,
            gemini_long_decode_frame(
                "capacity-first",
                "CONTINUATION",
                json!([first_part]),
                Some("capacity-token"),
                Some(json!({"candidatesTokenCount": 1})),
            ),
        );
        let pending = driver
            .complete_provider_dispatch_with_retry(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                first_attempt.clone(),
                Ok(first_events),
            )
            .unwrap();
        assert!(matches!(
            pending,
            RuntimeStep::Blocked(RuntimeProgress::ProviderContinuationPending {
                checkpoint_attempt_id
            }) if checkpoint_attempt_id == first_attempt
        ));
        let RuntimeStep::ProviderDispatch {
            attempt_id: final_attempt,
            request: final_request,
        } = driver
            .resume_provider_continuation(&mut journal, &mut ids, first_attempt)
            .unwrap()
        else {
            panic!("the confirmed checkpoint must dispatch the next hop");
        };
        let final_parts = if replay_capacity {
            json!([
                {"text": "b".repeat(131_072), "thought": true},
                {"text": "ok"}
            ])
        } else {
            json!([{"text": "b".repeat(32_769)}])
        };
        let final_events = gemini_long_decode_normalize(
            &adapter,
            &target,
            &final_request,
            70_000,
            gemini_long_decode_frame(
                "capacity-final",
                "STOP",
                final_parts,
                None,
                Some(json!({"candidatesTokenCount": 2})),
            ),
        );
        let result = driver
            .complete_provider_dispatch_with_retry(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                final_attempt,
                Ok(final_events),
            )
            .unwrap();
        assert!(matches!(
            result,
            RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
        ));
        let attempts = journal.projection().current_turn().unwrap().attempts();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].outcome(), Some(ModelAttemptOutcome::Incomplete));
        assert_eq!(attempts[1].outcome(), Some(ModelAttemptOutcome::Completed));
        assert_eq!(attempts[0].usage()[0].output_tokens(), Some(1));
        assert_eq!(attempts[1].usage()[0].output_tokens(), Some(2));
        assert!(attempts[1].assistant_items().is_empty());
        if replay_capacity {
            assert!(matches!(
                attempts[1].response_rejection(),
                Some(ResponseRejection::ReplayCapacityExceeded { actual_bytes, limit_bytes })
                    if actual_bytes > limit_bytes && limit_bytes == codepursuit_core::MAX_RESPONSE_REPLAY_BYTES
            ));
        } else {
            assert_eq!(
                attempts[1].response_rejection(),
                Some(ResponseRejection::AssistantTextCapacityExceeded {
                    actual_bytes: 65_537,
                    limit_bytes: codepursuit_core::MAX_CONTEXT_FRAGMENT_BYTES,
                })
            );
        }
        assert_eq!(planner.call_count(), 0);
    }
}

#[test]
fn gemini_long_decode_opaque_containers_count_serialized_bytes() {
    use crate::gemini_parts::{GeminiCheckpoint, GeminiOriginalInput};
    use codepursuit_core::MAX_PROVIDER_CONTINUATION_BYTES;

    let target = gemini_target();
    let request = empty_start_request("opaque-input");
    let tool = |description: String| {
        ProviderToolDefinition::new("opaque_probe", description, json!({"type": "object"})).unwrap()
    };
    let empty_adapter = GeminiGenerateContentAdapter::new(target.clone())
        .unwrap()
        .tools(vec![tool(String::new())]);
    let empty_encoded = empty_adapter
        .encode_request(&request, std::num::NonZeroU32::new(70_000))
        .unwrap();
    let empty_input = GeminiOriginalInput::capture(
        empty_encoded.body(),
        &target,
        empty_encoded
            .gemini_tool_names()
            .unwrap()
            .canonical_to_wire()
            .clone(),
    )
    .unwrap();
    let input_overhead = serde_json::to_string(&empty_input).unwrap().len();
    let padding = MAX_PROVIDER_CONTINUATION_BYTES - input_overhead;
    for extra in [0, 1] {
        let adapter = GeminiGenerateContentAdapter::new(target.clone())
            .unwrap()
            .tools(vec![tool("x".repeat(padding + extra))]);
        let encoded = adapter
            .encode_request(&request, std::num::NonZeroU32::new(70_000))
            .unwrap();
        assert!(encoded.body().len() <= MAX_NATIVE_REQUEST_BYTES);
        let events = adapter.normalize_for_encoded_request(
            &request,
            &encoded,
            &target,
            request.attempt_id(),
            &[gemini_long_decode_frame(
                "opaque-response",
                "CONTINUATION",
                json!([{"text":"part"}]),
                Some("opaque-token"),
                Some(json!({"candidatesTokenCount":1})),
            )],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&events).outcome(),
            codepursuit_core::ModelAttemptOutcome::Incomplete
        );
        assert!(events.iter().any(|event| matches!(
            event, ProviderEvent::UsageObserved { usage, .. } if usage.output_tokens() == Some(1)
        )));
        if extra == 0 {
            let input = gemini_long_decode_offer(&events).original_input.unwrap();
            assert_eq!(input.as_str().len(), MAX_PROVIDER_CONTINUATION_BYTES);
        } else {
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, ProviderEvent::ContinuationOffered { .. }))
            );
            assert!(matches!(terminal(&events).cause(),
                Some(ProviderTerminalCause::Incomplete(reason))
                    if reason.as_str() == "Gemini continuation input exceeds the byte limit"));
        }
    }

    let checkpoint = |size| {
        GeminiCheckpoint::new(
            vec![json!({"text": "x".repeat(size)})],
            "response".to_owned(),
            0,
            "token".to_owned(),
            1,
        )
    };
    let checkpoint_overhead = serde_json::to_string(&checkpoint(0)).unwrap().len();
    let padding = MAX_PROVIDER_CONTINUATION_BYTES - checkpoint_overhead;
    let exact = checkpoint(padding).into_opaque().unwrap();
    assert_eq!(exact.as_str().len(), MAX_PROVIDER_CONTINUATION_BYTES);
    assert_eq!(
        checkpoint(padding + 1).into_opaque().unwrap_err().detail(),
        "Gemini continuation checkpoint exceeds the byte limit"
    );
}

#[test]
fn gemini_long_decode_requires_the_complete_original_target_before_dispatch() {
    let target = gemini_target();
    let adapter = GeminiGenerateContentAdapter::new(target.clone()).unwrap();
    let first = gemini_long_decode_normalize(
        &adapter,
        &target,
        &empty_start_request("target-first"),
        70_000,
        gemini_long_decode_frame(
            "target-response",
            "CONTINUATION",
            json!([{"text":"part"}]),
            Some("target-token"),
            Some(json!({"candidatesTokenCount":1})),
        ),
    );
    let offer = gemini_long_decode_offer(&first);
    let original_input = offer.original_input.unwrap();
    assert!(!original_input.as_str().contains(SECRET_CANARY));
    assert!(!original_input.as_str().contains("x-goog-api-key"));
    assert!(!original_input.as_str().contains("authorization"));
    let next = ProviderRequest::NativeContinuation {
        attempt_id: ModelAttemptId::new("target-next").unwrap(),
        original_input,
        checkpoints: vec![offer.checkpoint],
    };

    let changed_model = target.with_model(ProviderModelIdentity::new("other-model").unwrap());
    assert!(target.same_connection(&changed_model));
    let changed_endpoint = ProviderEndpointV1::new(
        target.endpoint().origin(),
        target.endpoint().base_path(),
        "other-destination",
    )
    .unwrap();
    let changed_surface = ProviderApiSurfaceV1::new("generate_content", "other-v1").unwrap();
    let variants = [
        changed_model,
        ProviderTargetV1::new(
            ProviderKind::new("other-gemini-kind").unwrap(),
            target.endpoint().clone(),
            target.account_profile().clone(),
            target.api_surface().clone(),
            target.model().clone(),
            target.transport_options_fingerprint().clone(),
        ),
        ProviderTargetV1::new(
            target.provider_kind().clone(),
            ProviderEndpointV1::new(
                "https://other-gemini.test",
                target.endpoint().base_path(),
                target.endpoint().destination_fingerprint(),
            )
            .unwrap(),
            target.account_profile().clone(),
            target.api_surface().clone(),
            target.model().clone(),
            target.transport_options_fingerprint().clone(),
        ),
        ProviderTargetV1::new(
            target.provider_kind().clone(),
            ProviderEndpointV1::new(
                target.endpoint().origin(),
                "/other-path",
                target.endpoint().destination_fingerprint(),
            )
            .unwrap(),
            target.account_profile().clone(),
            target.api_surface().clone(),
            target.model().clone(),
            target.transport_options_fingerprint().clone(),
        ),
        ProviderTargetV1::new(
            target.provider_kind().clone(),
            changed_endpoint,
            target.account_profile().clone(),
            target.api_surface().clone(),
            target.model().clone(),
            target.transport_options_fingerprint().clone(),
        ),
        ProviderTargetV1::new(
            target.provider_kind().clone(),
            target.endpoint().clone(),
            AccountProfileIdentity::profile("other-gemini-profile").unwrap(),
            target.api_surface().clone(),
            target.model().clone(),
            target.transport_options_fingerprint().clone(),
        ),
        ProviderTargetV1::new(
            target.provider_kind().clone(),
            target.endpoint().clone(),
            AccountProfileIdentity::Anonymous,
            target.api_surface().clone(),
            target.model().clone(),
            target.transport_options_fingerprint().clone(),
        ),
        ProviderTargetV1::new(
            target.provider_kind().clone(),
            target.endpoint().clone(),
            target.account_profile().clone(),
            ProviderApiSurfaceV1::new("other-surface", target.api_surface().revision()).unwrap(),
            target.model().clone(),
            target.transport_options_fingerprint().clone(),
        ),
        ProviderTargetV1::new(
            target.provider_kind().clone(),
            target.endpoint().clone(),
            target.account_profile().clone(),
            changed_surface,
            target.model().clone(),
            target.transport_options_fingerprint().clone(),
        ),
        ProviderTargetV1::new(
            target.provider_kind().clone(),
            target.endpoint().clone(),
            target.account_profile().clone(),
            target.api_surface().clone(),
            target.model().clone(),
            ProviderTransportOptionsFingerprint::new("other-transport").unwrap(),
        ),
    ];
    for changed in variants {
        let workspace = WorkspaceId::new("target-workspace").unwrap();
        let (broker, leases) = counting_broker(&changed);
        let mut port = HttpProviderPort::new(
            workspace.clone(),
            changed.clone(),
            Box::new(adapter.clone()),
            HttpTransport::with_fake(|_| panic!("a different target must never be sent")),
            WorkspaceEgressGrant::new(workspace, changed, u64::MAX),
            Box::new(broker),
        );
        for request in [next.clone(), empty_start_request("ordinary-model-request")] {
            let error = port.send(request).unwrap_err();
            assert_eq!(
                error.kind(),
                &RuntimePortErrorKind::ProviderDispatchNotStarted
            );
        }
        assert_eq!(leases.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn gemini_long_decode_abnormal_terminal_never_offers_a_checkpoint() {
    use codepursuit_core::{ModelAttemptOutcome, UsageFinality};

    let target = gemini_target();
    let adapter = GeminiGenerateContentAdapter::new(target.clone()).unwrap();
    let first = gemini_long_decode_normalize(
        &adapter,
        &target,
        &empty_start_request("abnormal-first"),
        70_000,
        gemini_long_decode_frame(
            "abnormal-source",
            "CONTINUATION",
            json!([{"text":"first"}]),
            Some("old-token"),
            Some(json!({"candidatesTokenCount":1})),
        ),
    );
    let offer = gemini_long_decode_offer(&first);
    let next = ProviderRequest::NativeContinuation {
        attempt_id: ModelAttemptId::new("abnormal-next").unwrap(),
        original_input: offer.original_input.unwrap(),
        checkpoints: vec![offer.checkpoint],
    };
    let encoded = adapter
        .encode_request(&next, std::num::NonZeroU32::new(70_000))
        .unwrap();
    for reason in ["CONTINUATION", "MAX_TOKENS"] {
        for transport_end in [NativeTransportEnd::IoError, NativeTransportEnd::LocalAbort] {
            let events = adapter.normalize_for_encoded_request(
                &next,
                &encoded,
                &target,
                next.attempt_id(),
                &[gemini_long_decode_frame(
                    "abnormal-response",
                    reason,
                    json!([{"text":"partial"}]),
                    Some("new-token"),
                    Some(json!({"candidatesTokenCount":1})),
                )],
                transport_end,
            );
            assert_eq!(
                terminal(&events).outcome(),
                ModelAttemptOutcome::OutcomeUnknown
            );
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, ProviderEvent::ContinuationOffered { .. }))
            );
            assert!(events.iter().any(|event| matches!(event,
                ProviderEvent::UsageObserved { usage, .. }
                    if usage.finality() == UsageFinality::Provisional && usage.output_tokens() == Some(1)
            )));
        }
        let events = adapter.normalize_for_encoded_request(
            &next,
            &encoded,
            &target,
            next.attempt_id(),
            &[
                gemini_long_decode_frame(
                    "abnormal-tail",
                    reason,
                    json!([{"text":"partial"}]),
                    Some("new-token"),
                    Some(json!({"candidatesTokenCount":1})),
                ),
                b"data: {\"unfinished\":".to_vec(),
            ],
            NativeTransportEnd::CleanEof,
        );
        assert_eq!(
            terminal(&events).outcome(),
            ModelAttemptOutcome::OutcomeUnknown
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ProviderEvent::ContinuationOffered { .. }))
        );
    }
    let late_candidate = json!({
        "responseId":"abnormal-late",
        "candidates":[{"index":0,"content":{"parts":[{"text":"after terminal"}]}}]
    });
    let events = adapter.normalize_for_encoded_request(
        &next,
        &encoded,
        &target,
        next.attempt_id(),
        &[
            gemini_long_decode_frame(
                "abnormal-late",
                "CONTINUATION",
                json!([{"text":"partial"}]),
                Some("new-token"),
                Some(json!({"candidatesTokenCount":1})),
            ),
            format!("data: {late_candidate}\n\n").into_bytes(),
        ],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        ModelAttemptOutcome::OutcomeUnknown
    );
    assert!(events.iter().any(|event| matches!(event,
        ProviderEvent::UsageObserved { usage, .. }
            if usage.finality() == UsageFinality::Provisional && usage.output_tokens() == Some(1)
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::ContinuationOffered { .. }))
    );
    let unfinished = json!({
        "responseId":"abnormal-unfinished",
        "candidates":[{"index":0,"content":{"parts":[{"text":"partial"}]},
                       "continuationToken":"new-token"}],
        "usageMetadata":{"candidatesTokenCount":1}
    });
    let events = adapter.normalize_for_encoded_request(
        &next,
        &encoded,
        &target,
        next.attempt_id(),
        &[format!("data: {unfinished}\n\n").into_bytes()],
        NativeTransportEnd::CleanEof,
    );
    assert_eq!(
        terminal(&events).outcome(),
        ModelAttemptOutcome::OutcomeUnknown
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ProviderEvent::ContinuationOffered { .. }))
    );
}

#[test]
fn gemini_long_decode_complete_invalid_tail_keeps_observed_usage_and_unknown() {
    use codepursuit_core::{
        AuthorizationDecision, ModelAttemptOutcome, RuntimeDriver, RuntimeProgress, RuntimeStep,
        SessionState, TurnTerminalState, UsageFinality,
    };
    use codepursuit_protocol::{ApprovalDecision, SessionId, TimestampSource};
    use codepursuit_testkit::{
        DeterministicClock, DeterministicIds, FakeJournal, FakeToolPlanner, RecordingAuthorizer,
        ScriptedApproval,
    };

    let late_candidate = json!({
        "responseId":"tail-response",
        "candidates":[{"index":0,"content":{"parts":[{"text":"late"}]}}],
        "usageMetadata":{"candidatesTokenCount":999}
    });
    for (case, reason, tail) in [
        (
            "invalid-json",
            "CONTINUATION",
            b"data: {not-json}\n\n".to_vec(),
        ),
        (
            "invalid-candidate",
            "MAX_TOKENS",
            format!("data: {late_candidate}\n\n").into_bytes(),
        ),
        ("invalid-utf8", "CONTINUATION", b"data: \xff\n\n".to_vec()),
    ] {
        let target = gemini_target();
        let workspace = WorkspaceId::new("tail-workspace").unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let requests = Arc::clone(&count);
        let first = gemini_long_decode_frame(
            "tail-response",
            reason,
            json!([{"text":"observed"}]),
            Some("tail-token"),
            Some(json!({"promptTokenCount":3,"candidatesTokenCount":3,
                        "thoughtsTokenCount":1,"totalTokenCount":7})),
        );
        let transport = HttpTransport::with_fake(move |_| {
            requests.fetch_add(1, Ordering::SeqCst);
            raw_response(200, vec![first.clone(), tail.clone()])
        });
        let (broker, _) = counting_broker(&target);
        let mut port = HttpProviderPort::new(
            workspace.clone(),
            target.clone(),
            Box::new(GeminiGenerateContentAdapter::new(target.clone()).unwrap()),
            transport,
            WorkspaceEgressGrant::new(workspace, target, u64::MAX),
            Box::new(broker),
        )
        .max_output_tokens(std::num::NonZeroU32::new(262_144));
        let mut journal = FakeJournal::new(
            SessionState::new(SessionId::new("tail-session").unwrap()),
            DeterministicClock::new(1_000, 1, TimestampSource::new("tail-clock").unwrap()).unwrap(),
            DeterministicIds::new("tail-journal").unwrap(),
        );
        let mut driver = RuntimeDriver::default();
        let mut ids = DeterministicIds::new("tail-owner").unwrap();
        let mut planner = FakeToolPlanner::ordered("unused", "{}", vec![], vec![], vec![]);
        let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
        let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = driver
            .start_turn_step(
                &mut journal,
                &mut ids,
                TurnId::new("tail-turn").unwrap(),
                "respond",
            )
            .unwrap()
        else {
            panic!("a new turn must dispatch a request");
        };
        let events = port.send(request).unwrap();
        let result = driver
            .complete_provider_dispatch_with_retry(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                attempt_id,
                Ok(events),
            )
            .unwrap();
        assert!(matches!(
            result,
            RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed))
        ));
        let attempt = journal.projection().current_attempt().unwrap();
        assert_eq!(
            attempt.outcome(),
            Some(ModelAttemptOutcome::OutcomeUnknown),
            "{case}: an illegal complete frame invalidates terminal proof"
        );
        assert!(matches!(
            attempt
                .terminal_detail()
                .and_then(|terminal| terminal.cause()),
            Some(ProviderTerminalCause::AbnormalEof)
        ));
        assert_eq!(attempt.usage().len(), 1, "{case}");
        assert_eq!(attempt.usage()[0].finality(), UsageFinality::Provisional);
        assert_eq!(attempt.usage()[0].input_tokens(), Some(3));
        assert_eq!(attempt.usage()[0].output_tokens(), Some(4));
        assert_eq!(attempt.usage()[0].reasoning_tokens(), Some(1));
        assert!(attempt.continuation_offer().is_none());
        assert!(attempt.assistant_items().is_empty());
        assert!(attempt.tool_calls().is_empty());
        assert_eq!(planner.call_count(), 0);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn gemini_long_decode_checks_full_tool_arguments_before_offering() {
    use codepursuit_core::{
        AuthorizationDecision, ModelAttemptOutcome, RuntimeDriver, RuntimeProgress, RuntimeStep,
        SessionState, TurnTerminalState, UsageFinality,
    };
    use codepursuit_protocol::{ApprovalDecision, SessionId, TimestampSource};
    use codepursuit_testkit::{
        DeterministicClock, DeterministicIds, FakeJournal, FakeToolPlanner, RecordingAuthorizer,
        ScriptedApproval,
    };

    for argument_bytes in [65_536, 65_537] {
        let arguments = json!({"payload":"x".repeat(argument_bytes - 14)});
        let serialized = serde_json::to_string(&arguments).unwrap();
        assert_eq!(serialized.len(), argument_bytes);
        assert_eq!(
            ToolProposal::new(
                ToolCallId::new("bounded-wire-call").unwrap(),
                "workspace.read",
                serialized,
            )
            .is_ok(),
            argument_bytes == 65_536
        );

        let target = gemini_target();
        let workspace = WorkspaceId::new("bounded-workspace").unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let requests = Arc::clone(&count);
        let first = gemini_long_decode_frame(
            "bounded-first",
            "CONTINUATION",
            json!([{"functionCall":{"id":"bounded-wire-call",
                                    "name":"workspace_read","args":arguments}}]),
            Some("bounded-token"),
            Some(json!({"promptTokenCount":3,"candidatesTokenCount":4,"totalTokenCount":7})),
        );
        let last = gemini_long_decode_frame(
            "bounded-last",
            "STOP",
            json!([{"text":"done"}]),
            None,
            Some(json!({"promptTokenCount":4,"candidatesTokenCount":5,"totalTokenCount":9})),
        );
        let transport =
            HttpTransport::with_fake(move |_| match requests.fetch_add(1, Ordering::SeqCst) {
                0 => raw_response(200, vec![first.clone()]),
                1 => raw_response(200, vec![last.clone()]),
                _ => panic!("unexpected extra HTTP exchange"),
            });
        let adapter = GeminiGenerateContentAdapter::new(target.clone())
            .unwrap()
            .tools(vec![
                ProviderToolDefinition::new("workspace.read", "Read", json!({"type":"object"}))
                    .unwrap(),
            ]);
        let (broker, _) = counting_broker(&target);
        let mut port = HttpProviderPort::new(
            workspace.clone(),
            target.clone(),
            Box::new(adapter),
            transport,
            WorkspaceEgressGrant::new(workspace, target, u64::MAX),
            Box::new(broker),
        )
        .max_output_tokens(std::num::NonZeroU32::new(262_144));
        let mut journal = FakeJournal::new(
            SessionState::new(SessionId::new("bounded-session").unwrap()),
            DeterministicClock::new(1_000, 1, TimestampSource::new("bounded-clock").unwrap())
                .unwrap(),
            DeterministicIds::new("bounded-journal").unwrap(),
        );
        let mut driver = RuntimeDriver::default();
        let mut ids = DeterministicIds::new("bounded-owner").unwrap();
        let mut planner = FakeToolPlanner::ordered("unused", "{}", vec![], vec![], vec![]);
        let mut authorizer = RecordingAuthorizer::new(AuthorizationDecision::Denied);
        let mut approval = ScriptedApproval::new(ApprovalDecision::Deny);
        let RuntimeStep::ProviderDispatch {
            attempt_id,
            request,
        } = driver
            .start_turn_step(
                &mut journal,
                &mut ids,
                TurnId::new("bounded-turn").unwrap(),
                "respond",
            )
            .unwrap()
        else {
            panic!("a new turn must dispatch a request");
        };
        let first_events = port.send(request).unwrap();
        let first_step = driver
            .complete_provider_dispatch_with_retry(
                &mut journal,
                &mut planner,
                &mut authorizer,
                &mut approval,
                &mut ids,
                attempt_id,
                Ok(first_events),
            )
            .unwrap();
        match first_step {
            RuntimeStep::Blocked(RuntimeProgress::ProviderContinuationPending {
                checkpoint_attempt_id,
            }) => {
                let RuntimeStep::ProviderDispatch {
                    attempt_id,
                    request,
                } = driver
                    .resume_provider_continuation(&mut journal, &mut ids, checkpoint_attempt_id)
                    .unwrap()
                else {
                    panic!("the offered checkpoint must create the next request");
                };
                let final_events = port.send(request).unwrap();
                if argument_bytes == 65_536 {
                    assert!(final_events.iter().any(|event| matches!(
                        event,
                        ProviderEvent::AssistantProposalAccepted { tool_call_ids, .. }
                            if tool_call_ids.len() == 1
                    )));
                } else {
                    driver
                        .complete_provider_dispatch_with_retry(
                            &mut journal,
                            &mut planner,
                            &mut authorizer,
                            &mut approval,
                            &mut ids,
                            attempt_id,
                            Ok(final_events),
                        )
                        .unwrap();
                }
            }
            RuntimeStep::Blocked(RuntimeProgress::Terminal(TurnTerminalState::Failed)) => {}
            other => panic!("unexpected first-hop result: {other:?}"),
        }

        let attempts = journal.projection().current_turn().unwrap().attempts();
        assert_eq!(attempts[0].outcome(), Some(ModelAttemptOutcome::Incomplete));
        assert_eq!(attempts[0].usage().len(), 1);
        assert_eq!(attempts[0].usage()[0].finality(), UsageFinality::Final);
        assert_eq!(attempts[0].usage()[0].output_tokens(), Some(4));
        assert!(attempts[0].tool_calls().is_empty());
        assert_eq!(planner.call_count(), 0);
        if argument_bytes == 65_536 {
            assert_eq!(count.load(Ordering::SeqCst), 2);
            assert!(attempts[0].continuation_offer().is_some());
        } else {
            assert_eq!(count.load(Ordering::SeqCst), 1, "no unsupportable next hop");
            assert_eq!(attempts.len(), 1);
            assert!(attempts[0].continuation_offer().is_none());
            assert!(matches!(
                attempts[0].terminal_detail().and_then(|terminal| terminal.cause()),
                Some(ProviderTerminalCause::Incomplete(reason))
                    if reason.as_str().contains("argument") && reason.as_str().contains("limit")
            ));
        }
    }
}

#[test]
fn builtin_gemini_adapter_emits_incremental_live_snapshots_and_keeps_terminal_proof_canonical() {
    let workspace_id = WorkspaceId::new("workspace-gemini-live").unwrap();
    let target = gemini_target();
    let request = ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("gemini-live-attempt").unwrap(),
        context: ContextCompiler::default()
            .compile(ContextEpoch(1), &[])
            .unwrap(),
    };
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(GeminiGenerateContentAdapter::new(target.clone()).unwrap()),
        HttpTransport::with_fake(live_gemini_response),
        WorkspaceEgressGrant::new(workspace_id, target.clone(), u64::MAX),
        Box::new(PlaceholderBroker::for_target(&target)),
    );
    let mut snapshots = Vec::new();

    let events = port
        .send_with_live(request, &mut |signal| snapshots.push(signal))
        .unwrap();

    let generated =
        codepursuit_protocol::ToolCallId::new("gemini-gemini-live-attempt-0-4").unwrap();
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::AssistantProposalAccepted { tool_call_ids, .. }
            if tool_call_ids == &[
                codepursuit_protocol::ToolCallId::new("live-gemini-call").unwrap(),
                generated.clone()
            ]
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::Terminal { terminal, .. }
            if terminal.outcome() == codepursuit_core::ModelAttemptOutcome::Completed
    )));
    assert!(
        snapshots
            .iter()
            .any(|signal| signal.assistant_text == "Hel")
    );
    assert!(snapshots.iter().any(|signal| {
        signal.assistant_text == "Hello"
            && signal.tool_calls.iter().any(|tool| {
                tool.tool_call_id.as_str() == "live-gemini-call"
                    && tool.arguments == r#"{"path":"README.md"}"#
            })
    }));
    assert!(snapshots.iter().any(|signal| {
        signal.tool_calls.iter().any(|tool| {
            tool.tool_call_id == generated && tool.arguments == r#"{"path":"Cargo.toml"}"#
        })
    }));
    assert!(snapshots.iter().all(|signal| {
        !signal.assistant_text.contains("HelHel")
            && !format!("{signal:?}").contains("live-gemini-private")
            && !format!("{signal:?}").contains("live-gemini-signature")
    }));
    assert!(
        snapshots
            .windows(2)
            .all(|signals| signals[1].response_bytes > signals[0].response_bytes)
    );
}

#[test]
fn reasoning_only_live_chunk_reports_response_bytes_without_private_reasoning() {
    let workspace_id = WorkspaceId::new("workspace-reasoning-live").unwrap();
    let target = target(
        "deepseek",
        "chat_completions",
        "https://deepseek.test",
        "/",
        "fixture-model",
        "deepseek-reasoning-live",
    );
    let request = ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("reasoning-live-attempt").unwrap(),
        context: ContextCompiler::default()
            .compile(ContextEpoch(1), &[])
            .unwrap(),
    };
    let adapter =
        ChatCompletionsAdapter::new(target.clone(), ChatCompletionsDialect::DeepSeek).unwrap();
    let mut port = HttpProviderPort::new(
        workspace_id.clone(),
        target.clone(),
        Box::new(adapter),
        HttpTransport::with_fake(live_deepseek_reasoning_response),
        WorkspaceEgressGrant::new(workspace_id, target.clone(), u64::MAX),
        Box::new(PlaceholderBroker::for_target(&target)),
    );
    let mut snapshots = Vec::new();

    let events = port
        .send_with_live(request, &mut |signal| snapshots.push(signal))
        .unwrap();

    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::Terminal { terminal, .. }
            if terminal.outcome() == codepursuit_core::ModelAttemptOutcome::Completed
    )));
    assert!(snapshots.len() >= 2);
    assert!(snapshots[0].assistant_text.is_empty());
    assert!(snapshots[0].public_reasoning.is_empty());
    assert!(snapshots[0].tool_calls.is_empty());
    assert_eq!(
        snapshots[0].response_bytes,
        live_deepseek_reasoning_chunks()[0].len() as u64
    );
    assert!(
        snapshots
            .windows(2)
            .all(|signals| signals[1].response_bytes > signals[0].response_bytes)
    );
    assert!(
        snapshots
            .iter()
            .any(|signal| signal.assistant_text == "visible")
    );
    assert!(snapshots.iter().all(|signal| {
        !serde_json::to_string(signal)
            .unwrap()
            .contains("private-reasoning")
    }));
}

#[test]
fn live_chunk_cadence_batches_fast_reads_and_flushes_the_tail() {
    let started = Instant::now();
    let mut cadence = LiveChunkCadence::new(started);

    assert!(!cadence.take_due(1024, started + Duration::from_millis(10)));
    assert!(!cadence.take_due(2048, started + Duration::from_millis(20)));
    assert!(!cadence.take_due(3072, started + Duration::from_millis(30)));
    assert!(cadence.take_due(4096, started + Duration::from_millis(40)));
    assert!(!cadence.take_due(4608, started + Duration::from_millis(45)));
    assert!(cadence.take_tail(4608));
    assert!(!cadence.take_tail(4608));

    let mut slow = LiveChunkCadence::new(started);
    assert!(!slow.take_due(1, started + Duration::from_millis(49)));
    assert!(slow.take_due(2, started + LIVE_CHUNK_MAX_DELAY));
    assert!(!slow.take_tail(MAX_NATIVE_EXCHANGE_BYTES + 1));

    let mut fast = LiveChunkCadence::new(started);
    let mut preview_bytes = 0;
    for total in (RESPONSE_CHUNK_BYTES..=MAX_NATIVE_EXCHANGE_BYTES).step_by(RESPONSE_CHUNK_BYTES) {
        if fast.take_due(total, started) {
            preview_bytes += total;
        }
    }
    if fast.take_tail(MAX_NATIVE_EXCHANGE_BYTES) {
        preview_bytes += MAX_NATIVE_EXCHANGE_BYTES;
    }
    assert!(preview_bytes <= 18 * MAX_NATIVE_EXCHANGE_BYTES);

    let mut large_slow = LiveChunkCadence::new(started);
    assert!(large_slow.take_due(MAX_NATIVE_EXCHANGE_BYTES / 2, started));
    assert!(large_slow.take_due(
        MAX_NATIVE_EXCHANGE_BYTES / 2 + 1,
        started + LIVE_CHUNK_MAX_DELAY,
    ));
}

#[test]
fn cancelled_reader_drains_chunks_already_in_the_channel() {
    struct QueuedBody {
        read: usize,
        third_read_started: mpsc::Sender<()>,
    }
    impl Read for QueuedBody {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.read += 1;
            match self.read {
                1 => {
                    buffer[..LIVE_CHUNK_BATCH_BYTES].fill(b'a');
                    Ok(LIVE_CHUNK_BATCH_BYTES)
                }
                2 => {
                    buffer[..4].copy_from_slice(b"tail");
                    Ok(4)
                }
                3 => {
                    let _ = self.third_read_started.send(());
                    Ok(0)
                }
                _ => unreachable!(),
            }
        }
    }

    let (third_tx, third_rx) = mpsc::channel();
    let response = ureq::http::Response::builder()
        .status(200)
        .body(ureq::Body::builder().reader(QueuedBody {
            read: 0,
            third_read_started: third_tx,
        }))
        .unwrap();
    let transport = HttpTransport::for_test();
    let cancellation = transport.cancellation();
    let mut sizes = Vec::new();
    let raw = transport.read_response(Ok(response), None, &mut |chunks| {
        sizes.push(chunks.iter().map(Vec::len).sum::<usize>());
        if sizes.len() == 1 {
            third_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            cancellation.cancel();
        }
    });
    assert_eq!(raw.transport_end, NativeTransportEnd::LocalAbort);
    assert_eq!(raw.diagnostic_event_type, None);
    assert_eq!(sizes, [LIVE_CHUNK_BATCH_BYTES, LIVE_CHUNK_BATCH_BYTES + 4]);
    assert!(raw.chunks.concat().ends_with(b"tail"));
}

#[test]
fn response_reader_stops_at_first_oversized_block_without_publishing_it() {
    struct OversizedBody {
        bytes_read: Arc<AtomicUsize>,
    }
    impl Read for OversizedBody {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            buffer.fill(b'x');
            self.bytes_read.fetch_add(buffer.len(), Ordering::SeqCst);
            Ok(buffer.len())
        }
    }
    let bytes_read = Arc::new(AtomicUsize::new(0));
    let response = ureq::http::Response::builder()
        .status(200)
        .body(ureq::Body::builder().reader(OversizedBody {
            bytes_read: Arc::clone(&bytes_read),
        }))
        .unwrap();
    let mut largest_published = 0;
    let raw = HttpTransport::for_test().read_response(Ok(response), None, &mut |chunks| {
        largest_published = chunks.iter().map(Vec::len).sum::<usize>();
    });
    let actual_read = bytes_read.load(Ordering::SeqCst);
    assert!(actual_read > MAX_NATIVE_EXCHANGE_BYTES);
    assert!(actual_read <= MAX_NATIVE_EXCHANGE_BYTES + RESPONSE_CHUNK_BYTES);
    assert!(largest_published <= MAX_NATIVE_EXCHANGE_BYTES);
    assert!(matches!(
        finish_response(raw),
        Err(HttpTransportError::ResponseTooLarge)
    ));
}

#[test]
fn panicked_response_reader_is_a_read_error_not_clean_eof() {
    struct PanickedBody;
    impl Read for PanickedBody {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("intentional response reader panic");
        }
    }
    let response = ureq::http::Response::builder()
        .status(200)
        .body(ureq::Body::builder().reader(PanickedBody))
        .unwrap();
    let raw = HttpTransport::for_test().read_response(Ok(response), None, &mut |_| {});
    assert_eq!(raw.transport_end, NativeTransportEnd::IoError);
    assert_eq!(
        raw.diagnostic_event_type,
        Some(DIAGNOSTIC_RESPONSE_READ_FAILED)
    );
}

#[test]
fn native_http_429_error_body_deadline_is_absolute_and_scoped_to_one_socket() {
    fn read_request(socket: &mut TcpStream) {
        let mut headers = Vec::new();
        let mut byte = [0_u8; 1];
        while !headers.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).unwrap();
            headers.push(byte[0]);
            assert!(
                headers.len() <= 16 * 1024,
                "local HTTP request headers bounded"
            );
        }
        let headers = String::from_utf8(headers).unwrap();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        let mut body = vec![0; content_length];
        socket.read_exact(&mut body).unwrap();
    }

    fn write_response(socket: &mut TcpStream, status: u16, body: &[u8]) {
        let reason = match status {
            200 => "OK",
            429 => "Too Many Requests",
            _ => panic!("unexpected local test status {status}"),
        };
        write!(
            socket,
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        socket.write_all(body).unwrap();
        socket.flush().unwrap();
    }

    fn prepared(address: std::net::SocketAddr) -> PreparedRequest<'static> {
        PreparedRequest {
            url: format!("http://{address}/v1/responses"),
            headers: vec![
                ("content-type", "application/json".to_owned()),
                ("accept", "text/event-stream".to_owned()),
            ],
            query: Vec::new(),
            body: b"{}",
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let success_body = format!(
        r#"{{"error":{{"code":"project_spend_limit_exceeded","message":"{SECRET_CANARY}"}},"request_id":"{ERROR_HEADER_CANARY}"}}"#
    )
    .into_bytes();
    let slow_body = format!(
        r#"{{"error":{{"code":"credit_balance_exhausted","message":"{}"}}}}"#,
        "slow-response-".repeat(16)
    )
    .into_bytes();
    let (cancel_body_started_tx, cancel_body_started_rx) = mpsc::sync_channel(0);
    let (cancel_body_release_tx, cancel_body_release_rx) = mpsc::sync_channel(0);
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        read_request(&mut socket);
        write_response(&mut socket, 429, &success_body);
        drop(socket);

        // A later response header arrives after the first body's two-second
        // deadline. An old timer must already be disarmed before this request.
        let (mut socket, _) = listener.accept().unwrap();
        read_request(&mut socket);
        thread::sleep(Duration::from_millis(2200));
        write_response(&mut socket, 200, b"");
        drop(socket);

        let (mut socket, _) = listener.accept().unwrap();
        read_request(&mut socket);
        let prefix_len = 10;
        write!(
            socket,
            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: {FIXED_RETRY_AFTER}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            slow_body.len()
        )
        .unwrap();
        socket.write_all(&slow_body[..prefix_len]).unwrap();
        socket.flush().unwrap();
        for byte in &slow_body[prefix_len..] {
            thread::sleep(Duration::from_millis(100));
            if socket.write_all(std::slice::from_ref(byte)).is_err() {
                break;
            }
        }
        drop(socket);

        let (mut socket, _) = listener.accept().unwrap();
        read_request(&mut socket);
        write!(
            socket,
            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{{"
        )
        .unwrap();
        socket.flush().unwrap();
        cancel_body_started_tx.send(()).unwrap();
        let _ = cancel_body_release_rx.recv_timeout(Duration::from_secs(3));
        drop(socket);

        let (mut socket, _) = listener.accept().unwrap();
        read_request(&mut socket);
        write_response(&mut socket, 200, b"");
    });

    let target = openai_target();
    let adapter = OpenAiResponsesAdapter::new(target.clone()).unwrap();
    let classifier = Some(&target);
    let transport = HttpTransport::new_for_local_http_test();
    let attempt = "socket-quota-body-complete";
    let raw = transport.send(prepared(address), classifier);
    let events = finish_response(raw).unwrap().normalize_for_request(
        &adapter,
        &empty_start_request(attempt),
        &ModelAttemptId::new(attempt).unwrap(),
    );
    assert!(matches!(
        terminal(&events).cause(),
        Some(ProviderTerminalCause::Failure(error))
            if error.class() == ProviderFailureClass::QuotaOrBilling
    ));
    assert!(!format!("{events:?}").contains(SECRET_CANARY));
    assert!(!format!("{events:?}").contains(ERROR_HEADER_CANARY));

    // Runtime::prepare_dispatch/send_inner resets the owner token before a new
    // request. The complete response's timer must not cancel its next socket.
    transport.cancellation().reset();
    let next = finish_response(transport.send(prepared(address), classifier)).unwrap();
    assert_eq!(next.status, Some(200));

    transport.cancellation().reset();
    let started = Instant::now();
    let timed_out = finish_response(transport.send(prepared(address), classifier)).unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_secs(1));
    assert!(elapsed < Duration::from_secs(5));
    assert_eq!(timed_out.status, Some(429));
    assert_eq!(timed_out.transport_end, NativeTransportEnd::CleanEof);
    let attempt = "socket-quota-body-deadline";
    let events = timed_out.normalize_for_request(
        &adapter,
        &empty_start_request(attempt),
        &ModelAttemptId::new(attempt).unwrap(),
    );
    assert!(matches!(
        terminal(&events).cause(),
        Some(ProviderTerminalCause::Failure(error))
            if error.class() == ProviderFailureClass::RateLimit
                && error.message().contains("HTTP 429")
                && error.message().contains(&format!(
                    "is {FIXED_RETRY_AFTER}."
                ))
    ));

    transport.cancellation().reset();
    let cancellation = transport.cancellation();
    let (raw, _) = thread::scope(|scope| {
        let request = scope.spawn(|| transport.send(prepared(address), classifier));
        cancel_body_started_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        cancellation.cancel();
        cancel_body_release_tx.send(()).unwrap();
        (request.join().unwrap(), ())
    });
    let events = finish_response(raw).unwrap().normalize_for_request(
        &adapter,
        &empty_start_request("socket-quota-body-user-cancel"),
        &ModelAttemptId::new("socket-quota-body-user-cancel").unwrap(),
    );
    assert!(matches!(
        terminal(&events).cause(),
        Some(ProviderTerminalCause::LocalTransportAbort)
    ));

    transport.cancellation().reset();
    let next = finish_response(transport.send(prepared(address), classifier)).unwrap();
    assert_eq!(next.status, Some(200));
    server.join().unwrap();
}

#[test]
fn cancellation_shuts_down_a_blocked_tls_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = mpsc::sync_channel(0);
    let (release_tx, release_rx) = mpsc::sync_channel(0);
    let server = thread::spawn(move || {
        let (_socket, _) = listener.accept().unwrap();
        accepted_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
    });

    let transport = HttpTransport::for_test();
    let cancellation = transport.cancellation();
    let (result_tx, result_rx) = mpsc::sync_channel(0);
    let request = thread::spawn(move || {
        result_tx
            .send(transport.send(
                PreparedRequest {
                    url: format!("https://{address}/blocked"),
                    headers: Vec::new(),
                    query: Vec::new(),
                    body: b"{}",
                },
                None,
            ))
            .unwrap();
    });

    accepted_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    cancellation.cancel();
    let response = result_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    release_tx.send(()).unwrap();
    request.join().unwrap();
    server.join().unwrap();

    assert_eq!(response.transport_end, NativeTransportEnd::LocalAbort);
}
