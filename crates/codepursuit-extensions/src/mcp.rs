mod catalog;

use crate::WorkspaceTrust;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use codepursuit_core::{
    EffectCancellationRequest, EffectDispatch, EffectExecutor, EffectRecovery, IntentDigest,
    PlannedEffect, RuntimePortError, ToolHandlerReturn, ToolIntent, ToolPrincipal,
    ToolPrincipalKind,
};
use codepursuit_platform::{
    AbortableTcpConnector, ManagedWorkspace, ProcessCancellation, ProcessExecutionError,
    ProcessFilesystemScope, ProcessIntent, ProcessNetworkPolicy, ProcessPreviewCapability,
    ProcessSandboxLevel, ProcessSession, ProcessStdin, ProcessTermination, PublicAddressResolver,
};
use codepursuit_protocol::{
    EffectId, EffectOutcome, InvalidToolResult, MAX_TOOL_RESULT_BYTES, McpResultMetadata,
    McpResultRepresentation, ToolCallId, ToolResult, ToolResultInjectionBoundary,
    ToolResultSensitivity, WorkspaceId,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, btree_map::Entry};
use std::error::Error;
use std::fmt;
use std::io::{BufRead, BufReader, Read};
#[cfg(feature = "test-support")]
use std::sync::Mutex;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use ureq::unversioned::resolver::{DefaultResolver, Resolver};
use ureq::unversioned::transport::{Connector, RustlsConnector};

pub const MCP_PROTOCOL_VERSION: &str = "2026-07-28";
const MCP_LEGACY_PROTOCOL_VERSION: &str = "2025-11-25";
pub const MCP_TOOL_OPERATION: &str = "mcp.tools/call";
const MCP_STDIO_CAPTURE_BYTES: usize = MAX_TOOL_RESULT_BYTES * 2;
const MCP_CANCELLATION_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
pub const MCP_CLIENT_NAME: &str = "codepursuit";
pub const MCP_CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
// Keep the finite remote framing bound independent from the stdio and ToolResult bounds.
const MCP_HTTP_RESPONSE_BYTES: usize = 1024 * 1024;
const MCP_HTTP_REQUEST_BYTES: usize = MCP_STDIO_CAPTURE_BYTES;
const MCP_HTTP_HEADER_BYTES: usize = 32 * 1024;
const MCP_HTTP_OUTBOUND_HEADER_BYTES: usize = 16 * 1024;
const MCP_HTTP_PARAMETER_HEADER_COUNT: usize = 64;
const MCP_HTTP_PARAMETER_HEADER_VALUE_BYTES: usize = 8 * 1024;
const MCP_HTTP_HEADER_SUFFIX_BYTES: usize = 128;
const MCP_UNKNOWN_REASON_GENERIC: &str = "no more specific response diagnosis is available";
const MCP_UNKNOWN_REASON_RECEIVE_LIMIT: &str = "response exceeded the local 1 MiB receive limit";
const MCP_UNKNOWN_REASON_INCOMPLETE: &str =
    "response ended or could not be read before a complete terminal response arrived";
const MCP_UNKNOWN_REASON_INVALID_RESPONSE: &str =
    "response format or request identity could not be validated";
const MCP_UNKNOWN_REASON_UNSUPPORTED_TOOL_RESULT: &str =
    "complete response contained an unsupported tool result";
const MCP_HTTP_RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
const MCP_HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MCP_HTTP_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const MCP_CREDENTIAL_BYTES: usize = 4 * 1024;
const MCP_SESSION_ID_BYTES: usize = 4 * 1024;

#[cfg(feature = "test-support")]
struct TestTlsRoot {
    endpoint: String,
    certificate: ureq::tls::Certificate<'static>,
}

#[cfg(feature = "test-support")]
static TEST_TLS_ROOT: Mutex<Option<TestTlsRoot>> = Mutex::new(None);

/// A scoped test-only certificate root bound to one complete loopback MCP endpoint.
#[cfg(feature = "test-support")]
pub struct McpTestTlsRootGuard {
    _private: (),
}

/// Register one test CA for an exact `https://127.0.0.1:<port>/...` endpoint.
///
/// This entry point is compiled only with the non-default `test-support` feature.
#[cfg(feature = "test-support")]
pub fn register_mcp_test_tls_root(
    endpoint: &str,
    ca_pem: &[u8],
) -> Result<McpTestTlsRootGuard, &'static str> {
    let uri: ureq::http::Uri = endpoint
        .parse()
        .map_err(|_| "test MCP TLS endpoint is invalid")?;
    let authority = uri
        .authority()
        .ok_or("test MCP TLS endpoint has no authority")?;
    if !uri
        .scheme_str()
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https"))
        || authority.host() != "127.0.0.1"
        || authority.port_u16().is_none_or(|port| port == 0)
        || endpoint.contains(['?', '#'])
        || !canonical_http_endpoint(endpoint).is_ok_and(|canonical| canonical == endpoint)
    {
        return Err("test MCP TLS roots require one canonical loopback HTTPS endpoint");
    }
    let certificate =
        ureq::tls::Certificate::from_pem(ca_pem).map_err(|_| "test MCP TLS CA is not valid PEM")?;
    let mut registered = TEST_TLS_ROOT
        .lock()
        .expect("test MCP TLS root registry is not poisoned");
    if registered.is_some() {
        return Err("a test MCP TLS root is already registered");
    }
    *registered = Some(TestTlsRoot {
        endpoint: endpoint.to_owned(),
        certificate,
    });
    Ok(McpTestTlsRootGuard { _private: () })
}

#[cfg(feature = "test-support")]
impl Drop for McpTestTlsRootGuard {
    fn drop(&mut self) {
        TEST_TLS_ROOT
            .lock()
            .expect("test MCP TLS root registry is not poisoned")
            .take();
    }
}

#[cfg(feature = "test-support")]
fn test_tls_root_for_endpoint(endpoint: &str) -> Option<ureq::tls::Certificate<'static>> {
    TEST_TLS_ROOT
        .lock()
        .expect("test MCP TLS root registry is not poisoned")
        .as_ref()
        .filter(|binding| binding.endpoint == endpoint)
        .map(|binding| binding.certificate.clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpProtocolVersion {
    V2026_07_28,
    V2025_11_25,
}

impl McpProtocolVersion {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V2026_07_28 => MCP_PROTOCOL_VERSION,
            Self::V2025_11_25 => MCP_LEGACY_PROTOCOL_VERSION,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            MCP_PROTOCOL_VERSION => Some(Self::V2026_07_28),
            MCP_LEGACY_PROTOCOL_VERSION => Some(Self::V2025_11_25),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpServerTrust {
    Trusted,
    Untrusted,
}

#[derive(Clone, PartialEq, Eq)]
enum McpServerTransport {
    Stdio {
        argv: Vec<String>,
        protocol_version: McpProtocolVersion,
        preview_port: Option<u16>,
    },
    StreamableHttp {
        endpoint: String,
        credential_env: Option<String>,
        egress_expires_at_unix_ms: u64,
        protocol_version: McpProtocolVersion,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub struct McpServerIdentity {
    id: String,
    transport: McpServerTransport,
    trust: McpServerTrust,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpServerIdentityView<'identity> {
    pub id: &'identity str,
    pub argv: &'identity [String],
    pub transport: &'static str,
    pub endpoint: Option<&'identity str>,
    pub protocol: &'static str,
    pub preview_port: Option<u16>,
    pub auth: Option<&'static str>,
    pub network: Option<&'static str>,
    pub trust: McpServerTrust,
}

impl McpServerIdentity {
    pub fn stdio(
        id: impl Into<String>,
        argv: Vec<String>,
        trust: McpServerTrust,
    ) -> Result<Self, McpError> {
        Self::stdio_with_options(id, argv, McpProtocolVersion::V2026_07_28, None, trust)
    }

    pub fn stdio_with_options(
        id: impl Into<String>,
        argv: Vec<String>,
        protocol_version: McpProtocolVersion,
        preview_port: Option<u16>,
        trust: McpServerTrust,
    ) -> Result<Self, McpError> {
        let id = id.into();
        if id.trim().is_empty() {
            return Err(McpError::InvalidConfiguration("MCP server id is empty"));
        }
        if argv.first().is_none_or(|executable| executable.is_empty()) {
            return Err(McpError::InvalidConfiguration(
                "MCP stdio server argv has no executable",
            ));
        }
        if preview_port == Some(0) {
            return Err(McpError::InvalidConfiguration(
                "MCP preview port must be nonzero",
            ));
        }
        Ok(Self {
            id,
            transport: McpServerTransport::Stdio {
                argv,
                protocol_version,
                preview_port,
            },
            trust,
        })
    }

    pub fn streamable_http(
        id: impl Into<String>,
        endpoint: &str,
        credential_env: Option<String>,
        egress_expires_at_unix_ms: u64,
        protocol_version: McpProtocolVersion,
        trust: McpServerTrust,
    ) -> Result<Self, McpError> {
        let id = id.into();
        if id.trim().is_empty() {
            return Err(McpError::InvalidConfiguration("MCP server id is empty"));
        }
        if let Some(name) = credential_env.as_deref()
            && !valid_credential_env_name(name)
        {
            return Err(McpError::InvalidConfiguration(
                "MCP credential environment name is invalid",
            ));
        }
        let endpoint = canonical_http_endpoint(endpoint)?;
        Ok(Self {
            id,
            transport: McpServerTransport::StreamableHttp {
                endpoint,
                credential_env,
                egress_expires_at_unix_ms,
                protocol_version,
            },
            trust,
        })
    }

    pub fn canonical_http_endpoint(endpoint: &str) -> Result<String, McpError> {
        canonical_http_endpoint(endpoint)
    }

    pub fn view(&self) -> McpServerIdentityView<'_> {
        match &self.transport {
            McpServerTransport::Stdio {
                argv,
                protocol_version,
                preview_port,
            } => McpServerIdentityView {
                id: &self.id,
                argv,
                transport: "stdio",
                endpoint: None,
                protocol: protocol_version.as_str(),
                preview_port: *preview_port,
                auth: None,
                network: None,
                trust: self.trust,
            },
            McpServerTransport::StreamableHttp {
                endpoint,
                credential_env,
                protocol_version,
                ..
            } => McpServerIdentityView {
                id: &self.id,
                argv: &[],
                transport: "streamable_http",
                endpoint: Some(endpoint),
                protocol: protocol_version.as_str(),
                preview_port: None,
                auth: credential_env.as_ref().map(|_| "bearer"),
                network: Some("https"),
                trust: self.trust,
            },
        }
    }

    fn is_remote(&self) -> bool {
        matches!(self.transport, McpServerTransport::StreamableHttp { .. })
    }

    fn protocol_version(&self) -> McpProtocolVersion {
        match &self.transport {
            McpServerTransport::Stdio {
                protocol_version, ..
            } => *protocol_version,
            McpServerTransport::StreamableHttp {
                protocol_version, ..
            } => *protocol_version,
        }
    }

    fn preview_port(&self) -> Option<u16> {
        match &self.transport {
            McpServerTransport::Stdio { preview_port, .. } => *preview_port,
            McpServerTransport::StreamableHttp { .. } => None,
        }
    }
}

fn explicit_authority_port(authority: &str) -> Result<Option<u16>, McpError> {
    let port_text = if authority.starts_with('[') {
        let end = authority.find(']').ok_or(McpError::InvalidConfiguration(
            "MCP HTTPS endpoint authority is invalid",
        ))?;
        let suffix = &authority[end + 1..];
        if suffix.is_empty() {
            None
        } else {
            Some(
                suffix
                    .strip_prefix(':')
                    .ok_or(McpError::InvalidConfiguration(
                        "MCP HTTPS endpoint port is invalid",
                    ))?,
            )
        }
    } else if let Some((_, port)) = authority.rsplit_once(':') {
        Some(port)
    } else {
        None
    };
    let Some(port_text) = port_text else {
        return Ok(None);
    };
    if port_text.is_empty() || !port_text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(McpError::InvalidConfiguration(
            "MCP HTTPS endpoint port is invalid",
        ));
    }
    port_text
        .parse::<u16>()
        .map(Some)
        .map_err(|_| McpError::InvalidConfiguration("MCP HTTPS endpoint port is invalid"))
}

fn valid_credential_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && name.len() <= 128
}

fn canonical_http_endpoint(endpoint: &str) -> Result<String, McpError> {
    if endpoint.len() > 2048 {
        return Err(McpError::InvalidConfiguration(
            "MCP HTTPS endpoint exceeds its byte bound",
        ));
    }
    if endpoint.contains(['?', '#']) {
        return Err(McpError::InvalidConfiguration(
            "MCP HTTPS endpoint cannot contain a query or fragment",
        ));
    }
    let uri: ureq::http::Uri = endpoint
        .parse()
        .map_err(|_| McpError::InvalidConfiguration("MCP HTTPS endpoint is invalid"))?;
    if !uri
        .scheme_str()
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https"))
    {
        return Err(McpError::InvalidConfiguration(
            "MCP endpoint must use HTTPS",
        ));
    }
    let authority = uri.authority().ok_or(McpError::InvalidConfiguration(
        "MCP HTTPS endpoint has no host",
    ))?;
    if authority.as_str().contains('@') || authority.host().is_empty() {
        return Err(McpError::InvalidConfiguration(
            "MCP HTTPS endpoint authority is invalid",
        ));
    }
    let raw_host = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']');
    let host = if raw_host.contains(':') {
        format!("[{raw_host}]")
    } else {
        raw_host.to_ascii_lowercase()
    };
    let port = explicit_authority_port(authority.as_str())?;
    let port = port.filter(|port| *port != 443);
    let path = uri.path_and_query().map_or("/", |value| value.as_str());
    let mut canonical = format!("https://{host}");
    if let Some(port) = port {
        canonical.push(':');
        canonical.push_str(&port.to_string());
    }
    if path.is_empty() {
        canonical.push('/');
    } else {
        canonical.push_str(path);
    }
    Ok(canonical)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpImplementation {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpServerDiscovery {
    pub supported_versions: Vec<String>,
    pub capabilities: Map<String, Value>,
    pub server_info: Option<McpImplementation>,
    pub instructions: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub input_schema: Map<String, Value>,
    pub output_schema: Option<Value>,
    pub header_bindings: Vec<McpHeaderBinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct McpHeaderBinding {
    pub property_path: Vec<String>,
    pub suffix: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpToolPage {
    pub tools: Vec<McpTool>,
    pub next_cursor: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolBinding {
    method: &'static str,
    server_id: String,
    tool_name: String,
    resources: Vec<String>,
    egress_destinations: Vec<String>,
    recovery: EffectRecovery,
    result_sensitivity: ToolResultSensitivity,
    header_bindings: Vec<McpHeaderBinding>,
}

impl McpToolBinding {
    pub fn new(
        server_id: impl Into<String>,
        tool_name: impl Into<String>,
        resources: Vec<String>,
        egress_destinations: Vec<String>,
        recovery: EffectRecovery,
        result_sensitivity: ToolResultSensitivity,
    ) -> Result<Self, McpError> {
        Self::new_with_headers(
            server_id,
            tool_name,
            resources,
            egress_destinations,
            recovery,
            result_sensitivity,
            Vec::new(),
        )
    }

    pub fn new_with_headers(
        server_id: impl Into<String>,
        tool_name: impl Into<String>,
        mut resources: Vec<String>,
        egress_destinations: Vec<String>,
        recovery: EffectRecovery,
        result_sensitivity: ToolResultSensitivity,
        mut header_bindings: Vec<McpHeaderBinding>,
    ) -> Result<Self, McpError> {
        let server_id = server_id.into();
        let tool_name = tool_name.into();
        if server_id.trim().is_empty() {
            return Err(McpError::InvalidConfiguration(
                "MCP binding server id is empty",
            ));
        }
        if tool_name.trim().is_empty() {
            return Err(McpError::InvalidConfiguration(
                "MCP binding tool name is empty",
            ));
        }
        header_bindings.sort_by(|left, right| {
            left.suffix
                .to_ascii_lowercase()
                .cmp(&right.suffix.to_ascii_lowercase())
                .then_with(|| left.property_path.cmp(&right.property_path))
        });
        if !header_bindings.is_empty() {
            let encoded = serde_json::to_vec(&header_bindings)
                .map_err(|error| McpError::Json(error.to_string()))?;
            let fingerprint = Sha256::digest(encoded);
            let mut hex = String::with_capacity(fingerprint.len() * 2);
            for byte in fingerprint {
                use std::fmt::Write as _;
                write!(&mut hex, "{byte:02x}").expect("writing to String cannot fail");
            }
            resources.push(format!("mcp-header-map-sha256:{hex}"));
        }
        Ok(Self {
            server_id,
            tool_name,
            method: "tools/call",
            resources,
            egress_destinations,
            recovery,
            result_sensitivity,
            header_bindings,
        })
    }

    pub fn intent(
        &self,
        workspace_id: WorkspaceId,
        tool_call_id: ToolCallId,
        effect_id: EffectId,
        arguments: Value,
    ) -> Result<ToolIntent, McpError> {
        if !arguments.is_object() {
            return Err(McpError::InvalidArguments);
        }
        let normalized_arguments = serde_json::to_string(&BoundToolCall {
            name: self.tool_name.clone(),
            arguments,
        })
        .map_err(|error| McpError::Json(error.to_string()))?;
        let principal =
            ToolPrincipal::new(ToolPrincipalKind::Mcp, self.server_id.clone(), workspace_id)
                .map_err(|error| McpError::InvalidIntent(error.to_string()))?;
        ToolIntent::new(
            tool_call_id,
            principal,
            MCP_TOOL_OPERATION,
            normalized_arguments,
            self.resources.clone(),
            self.egress_destinations.clone(),
            vec![PlannedEffect::new(effect_id, self.recovery.clone())],
        )
        .map_err(|error| McpError::InvalidIntent(error.to_string()))
    }

    fn result_source(&self, representation: McpResultRepresentation) -> McpResultMetadata {
        McpResultMetadata {
            server_id: self.server_id.clone(),
            tool_name: self.tool_name.clone(),
            resources: self.resources.clone(),
            egress_destinations: self.egress_destinations.clone(),
            representation,
        }
    }
}

struct McpSecret(Vec<u8>);

impl McpSecret {
    fn from_env(name: &str) -> Result<Self, McpError> {
        let value = std::env::var(name).map_err(|_| McpError::CredentialUnavailable)?;
        if value.is_empty()
            || value.len() > MCP_CREDENTIAL_BYTES
            || !value.bytes().all(|byte| matches!(byte, 0x21..=0x7e))
        {
            return Err(McpError::InvalidCredential);
        }
        Ok(Self(value.into_bytes()))
    }

    fn expose(&self) -> &str {
        std::str::from_utf8(&self.0).expect("validated credential is visible ASCII")
    }
}

impl Drop for McpSecret {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

/// An OAuth access token handed from the product auth store to one concrete MCP client.
/// The token is kept private, redacted from remote replies, and cleared on drop.
pub struct McpBearerCredential {
    secret: McpSecret,
    grant_id: String,
}

impl McpBearerCredential {
    pub fn new(access_token: String, grant_id: String) -> Result<Self, McpError> {
        if access_token.is_empty()
            || access_token.len() > MCP_CREDENTIAL_BYTES
            || !access_token.bytes().all(|byte| matches!(byte, 0x21..=0x7e))
            || grant_id.is_empty()
            || grant_id.len() > 128
            || !grant_id.bytes().all(|byte| matches!(byte, 0x21..=0x7e))
        {
            return Err(McpError::InvalidCredential);
        }
        Ok(Self {
            secret: McpSecret(access_token.into_bytes()),
            grant_id,
        })
    }
}

struct McpSessionId(Vec<u8>);

impl McpSessionId {
    fn from_header(value: &ureq::http::HeaderValue) -> Result<Self, McpError> {
        let value = value.as_bytes();
        if value.is_empty()
            || value.len() > MCP_SESSION_ID_BYTES
            || !value.iter().all(|byte| matches!(byte, 0x21..=0x7e))
        {
            return Err(McpError::InvalidSessionId);
        }
        Ok(Self(value.to_vec()))
    }

    fn expose(&self) -> &str {
        std::str::from_utf8(&self.0).expect("validated MCP session id is visible ASCII")
    }
}

impl Drop for McpSessionId {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

struct RemoteHttpTransport {
    endpoint: String,
    egress_expires_at_unix_ms: u64,
    credential: Option<McpSecret>,
    oauth_grant_id: Option<String>,
    require_public_addresses: bool,
    session_id: Option<McpSessionId>,
}

#[derive(Debug)]
enum RemoteResolver {
    Configured(DefaultResolver),
    Public(PublicAddressResolver<DefaultResolver>),
}

impl Resolver for RemoteResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        match self {
            Self::Configured(resolver) => resolver.resolve(uri, config, timeout),
            Self::Public(resolver) => resolver.resolve(uri, config, timeout),
        }
    }
}

struct McpResponse {
    result: Value,
    session_id: Option<McpSessionId>,
}

struct RemoteHttpResponse {
    status: u16,
    content_type: Option<String>,
    body: ureq::Body,
    session_id: Option<McpSessionId>,
}

#[derive(Debug)]
struct McpConnectProofConnector<C> {
    inner: C,
    transport_ready: Arc<AtomicBool>,
}

impl<C: Connector<()>> Connector<()> for McpConnectProofConnector<C> {
    type Out = C::Out;

    fn connect(
        &self,
        details: &ureq::unversioned::transport::ConnectionDetails,
        chained: Option<()>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let transport = self.inner.connect(details, chained)?;
        if transport.is_some() {
            // ureq may begin TLS handshake and request transmission only after
            // this full connector chain returns. This proof stays conservative:
            // every later error is treated as potentially sent.
            self.transport_ready.store(true, Ordering::SeqCst);
        }
        Ok(transport)
    }
}

pub struct McpClient {
    catalog: catalog::Catalog,
    workspace: Arc<ManagedWorkspace>,
    identity: McpServerIdentity,
    remote: Option<RemoteHttpTransport>,
    sandbox_level: ProcessSandboxLevel,
    timeout: Duration,
    cancellation: ProcessCancellation,
    process: Option<ProcessSession>,
    next_request_id: u64,
    filesystem: ProcessFilesystemScope,
    preview: Option<ProcessPreviewCapability>,
    legacy_initialize_attempted: bool,
    legacy_session_ready: bool,
}

impl McpClient {
    pub fn new(
        workspace: Arc<ManagedWorkspace>,
        workspace_trust: WorkspaceTrust,
        identity: McpServerIdentity,
        sandbox_level: ProcessSandboxLevel,
        timeout: Duration,
        cancellation: ProcessCancellation,
        filesystem: ProcessFilesystemScope,
    ) -> Result<Self, McpError> {
        Self::new_with_preview(
            workspace,
            workspace_trust,
            identity,
            sandbox_level,
            timeout,
            cancellation,
            filesystem,
            None,
        )
    }

    // These constructor inputs are distinct session bindings/capabilities; keep them explicit
    // rather than hiding authorization-relevant values inside a generic options object.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_preview(
        workspace: Arc<ManagedWorkspace>,
        workspace_trust: WorkspaceTrust,
        identity: McpServerIdentity,
        sandbox_level: ProcessSandboxLevel,
        timeout: Duration,
        cancellation: ProcessCancellation,
        filesystem: ProcessFilesystemScope,
        preview: Option<ProcessPreviewCapability>,
    ) -> Result<Self, McpError> {
        if workspace_trust == WorkspaceTrust::Untrusted {
            return Err(McpError::UntrustedWorkspace);
        }
        match (identity.preview_port(), preview.as_ref()) {
            (None, None) => {}
            (Some(port), Some(preview)) if port == preview.port() => {}
            _ => {
                return Err(McpError::InvalidConfiguration(
                    "stdio preview port does not match its owner capability",
                ));
            }
        }
        let remote = match &identity.transport {
            McpServerTransport::Stdio { .. } => None,
            McpServerTransport::StreamableHttp {
                endpoint,
                credential_env,
                egress_expires_at_unix_ms,
                protocol_version: _,
            } => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| McpError::ClockBeforeEpoch)?
                    .as_millis()
                    .try_into()
                    .unwrap_or(u64::MAX);
                if now >= *egress_expires_at_unix_ms {
                    return Err(McpError::RemoteEgressExpired {
                        expires_at_unix_ms: *egress_expires_at_unix_ms,
                    });
                }
                let credential = credential_env
                    .as_deref()
                    .map(McpSecret::from_env)
                    .transpose()?;
                Some(RemoteHttpTransport {
                    endpoint: endpoint.clone(),
                    egress_expires_at_unix_ms: *egress_expires_at_unix_ms,
                    credential,
                    oauth_grant_id: None,
                    require_public_addresses: false,
                    session_id: None,
                })
            }
        };
        Ok(Self {
            workspace,
            identity,
            remote,
            sandbox_level,
            timeout,
            cancellation,
            process: None,
            next_request_id: 1,
            filesystem,
            preview,
            catalog: catalog::Catalog::default(),
            legacy_initialize_attempted: false,
            legacy_session_ready: false,
        })
    }

    /// Attach an OAuth token from the product-owned auth store. OAuth-bound endpoints use the
    /// public-address resolver; the existing static environment credential path is unchanged.
    pub fn with_oauth_credential(
        mut self,
        credential: McpBearerCredential,
    ) -> Result<Self, McpError> {
        let remote = self
            .remote
            .as_mut()
            .ok_or(McpError::OAuthRequiresRemoteServer)?;
        if remote.credential.is_some() {
            return Err(McpError::OAuthWithStaticCredential);
        }
        remote.credential = Some(credential.secret);
        remote.oauth_grant_id = Some(credential.grant_id);
        remote.require_public_addresses = true;
        Ok(self)
    }

    /// Replace an OAuth access token while requiring the grant to remain the one bound at open.
    pub fn replace_oauth_credential(
        &mut self,
        credential: McpBearerCredential,
    ) -> Result<(), McpError> {
        let remote = self
            .remote
            .as_mut()
            .ok_or(McpError::OAuthRequiresRemoteServer)?;
        if remote.oauth_grant_id.as_deref() != Some(credential.grant_id.as_str()) {
            return Err(McpError::OAuthGrantChanged);
        }
        remote.credential = Some(credential.secret);
        remote.require_public_addresses = true;
        Ok(())
    }

    /// Set the bound for the next exchange, including any process startup.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    pub fn discover(&mut self) -> Result<McpServerDiscovery, McpError> {
        if self.identity.protocol_version() == McpProtocolVersion::V2025_11_25 {
            let discovery = self.discover_legacy()?;
            self.catalog.capabilities = discovery.capabilities.clone();
            return Ok(discovery);
        }
        let params = Map::new();
        let response = self.request("server/discover", params, None, &[])?;
        let result = complete_result(response.result, self.identity.protocol_version())?;
        let supported_versions =
            string_array(result.get("supportedVersions"), "supportedVersions")?;
        if !supported_versions
            .iter()
            .any(|version| version == MCP_PROTOCOL_VERSION)
        {
            return Err(McpError::UnsupportedProtocolVersion);
        }
        let capabilities = result
            .get("capabilities")
            .and_then(Value::as_object)
            .cloned()
            .ok_or(McpError::InvalidResponse("capabilities is not an object"))?;
        let server_info = result
            .get("_meta")
            .and_then(Value::as_object)
            .and_then(|meta| meta.get("io.modelcontextprotocol/serverInfo"))
            .and_then(parse_implementation);
        let instructions = optional_string(result.get("instructions"), "instructions")?;
        self.catalog.capabilities = capabilities.clone();
        Ok(McpServerDiscovery {
            supported_versions,
            capabilities,
            server_info,
            instructions,
        })
    }

    fn discover_legacy(&mut self) -> Result<McpServerDiscovery, McpError> {
        if self.legacy_initialize_attempted {
            return Err(McpError::LegacySessionUnavailable);
        }
        let handshake_timeout = self.timeout;
        let handshake_started = Instant::now();
        self.legacy_initialize_attempted = true;
        let params = Map::from_iter([
            (
                "protocolVersion".to_owned(),
                Value::String(MCP_LEGACY_PROTOCOL_VERSION.to_owned()),
            ),
            ("capabilities".to_owned(), json!({})),
            (
                "clientInfo".to_owned(),
                json!({"name": MCP_CLIENT_NAME, "version": MCP_CLIENT_VERSION}),
            ),
        ]);
        let response = self.request("initialize", params, None, &[])?;
        let initialized = parse_legacy_initialize_result(&response.result)?;

        if let Some(remote) = self.remote.as_mut() {
            remote.session_id = response.session_id;
        }
        self.timeout = handshake_timeout.saturating_sub(handshake_started.elapsed());
        let notification_result = if self.identity.is_remote() {
            self.remote_notification("notifications/initialized")
        } else {
            self.stdio_notification("notifications/initialized")
        };
        self.timeout = handshake_timeout;
        notification_result?;
        self.legacy_session_ready = true;
        Ok(McpServerDiscovery {
            supported_versions: vec![MCP_LEGACY_PROTOCOL_VERSION.to_owned()],
            capabilities: initialized.capabilities,
            server_info: Some(initialized.server_info),
            instructions: initialized.instructions,
        })
    }

    pub fn list_tools(&mut self, cursor: Option<&str>) -> Result<McpToolPage, McpError> {
        let mut params = Map::new();
        if let Some(cursor) = cursor {
            params.insert("cursor".to_owned(), Value::String(cursor.to_owned()));
        }
        let response = self.request("tools/list", params, None, &[])?;
        let result = complete_result(response.result, self.identity.protocol_version())?;
        let raw_tools = result
            .get("tools")
            .and_then(Value::as_array)
            .ok_or(McpError::InvalidResponse("tools is not an array"))?;
        let mut tools = Vec::with_capacity(raw_tools.len());
        let mut warnings = Vec::new();
        for raw_tool in raw_tools {
            match parse_tool(raw_tool, self.identity.is_remote()) {
                Ok(tool) => tools.push(tool),
                Err(McpError::InvalidHeaderAnnotation) => {
                    warnings.push(
                        "A remote MCP tool with an invalid x-mcp-header annotation was excluded."
                            .to_owned(),
                    );
                }
                Err(error) => return Err(error),
            }
        }
        let next_cursor = optional_string(result.get("nextCursor"), "nextCursor")?;
        Ok(McpToolPage {
            tools,
            next_cursor,
            warnings,
        })
    }

    fn call_tool(
        &mut self,
        intent_digest: &IntentDigest,
        tool_name: &str,
        arguments: Value,
        sensitivity: ToolResultSensitivity,
        header_bindings: &[McpHeaderBinding],
    ) -> Result<(EffectOutcome, ToolResult, Option<SelectedMcpResult>), McpError> {
        let headers = if self.identity.is_remote() {
            values_for_headers(&arguments, header_bindings)?
        } else {
            Vec::new()
        };
        let mut params = Map::new();
        params.insert("name".to_owned(), Value::String(tool_name.to_owned()));
        params.insert("arguments".to_owned(), arguments);
        let response = self.request("tools/call", params, Some(intent_digest.clone()), &headers)?;
        match parse_call_result(
            response.result,
            self.identity.protocol_version(),
            sensitivity,
        ) {
            Ok(result) => Ok(result),
            Err(error) if self.identity.is_remote() => Err(remote_tool_result_error(error)),
            Err(_) if self.identity.preview_port().is_some() => {
                Err(McpError::PreviewOutcomeUnknown)
            }
            Err(error) => Err(McpError::StdioOutcomeUnknown(Box::new(error))),
        }
    }

    fn request(
        &mut self,
        method: &str,
        mut params: Map<String, Value>,
        intent_digest: Option<IntentDigest>,
        parameter_headers: &[(String, String)],
    ) -> Result<McpResponse, McpError> {
        let protocol_version = self.identity.protocol_version();
        if protocol_version == McpProtocolVersion::V2026_07_28 {
            params.insert("_meta".to_owned(), request_meta());
        } else if method != "initialize" && !self.legacy_session_ready {
            return Err(McpError::LegacySessionUnavailable);
        }
        let request_id = format!("codepursuit-{}", self.next_request_id);
        self.next_request_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": method,
            "params": params,
        });
        let mut encoded =
            serde_json::to_vec(&request).map_err(|error| McpError::Json(error.to_string()))?;
        if encoded.len() > MCP_HTTP_REQUEST_BYTES {
            return Err(McpError::RequestTooLarge);
        }
        if self.identity.is_remote() {
            let intent_digest = match intent_digest {
                Some(intent_digest) => intent_digest,
                None => self.read_request_digest(method, &request)?,
            };
            let _intent_digest = intent_digest;
            return self.remote_request(method, &request_id, &request, &encoded, parameter_headers);
        }
        encoded.push(b'\n');
        if encoded.len() > MCP_STDIO_CAPTURE_BYTES {
            return Err(McpError::RequestTooLarge);
        }
        let intent_digest = match intent_digest {
            Some(intent_digest) => intent_digest,
            None => self.read_request_digest(method, &request)?,
        };
        let started = Instant::now();
        if self.process.is_none() {
            let intent = ProcessIntent {
                intent_digest,
                argv: match &self.identity.transport {
                    McpServerTransport::Stdio { argv, .. } => argv.clone(),
                    McpServerTransport::StreamableHttp { .. } => {
                        unreachable!("remote requests do not start a process")
                    }
                },
                cwd: None,
                environment: self.workspace.process_environment(),
                stdin: ProcessStdin::Null,
                capture_limit_bytes: MCP_STDIO_CAPTURE_BYTES,
                timeout: self.timeout,
                requested_network: ProcessNetworkPolicy::Denied,
                requested_filesystem: self.filesystem,
            };
            self.process = Some(if let Some(preview) = &self.preview {
                self.workspace.start_process_session_with_preview(
                    &intent,
                    self.sandbox_level,
                    &self.cancellation,
                    preview,
                )?
            } else {
                self.workspace.start_process_session(
                    &intent,
                    self.sandbox_level,
                    &self.cancellation,
                )?
            });
        }
        let process = self
            .process
            .as_mut()
            .expect("the MCP child has been started");
        let mut sent = false;
        let mut possibly_dispatched = false;
        let result = (|| {
            match process.write_with_progress(
                &encoded,
                self.timeout.saturating_sub(started.elapsed()),
                &self.cancellation,
            ) {
                Ok(()) => possibly_dispatched = true,
                Err(error) => {
                    possibly_dispatched = error.bytes_written() > 0;
                    return Err(error.into_error().into());
                }
            }
            sent = true;
            loop {
                let remaining = self.timeout.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(McpError::ProcessTerminated(ProcessTermination::TimedOut));
                }
                let line =
                    process.read_line(MCP_STDIO_CAPTURE_BYTES, remaining, &self.cancellation)?;
                let response: Value = serde_json::from_slice(&line)
                    .map_err(|error| McpError::Json(error.to_string()))?;
                let method = response
                    .get("method")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(result) = parse_rpc_response(response, &request_id)? {
                    return Ok(McpResponse {
                        result,
                        session_id: None,
                    });
                }
                if let Some(method) = method {
                    self.catalog.notice(&method);
                }
            }
        })();
        if let Err(error) = &result {
            if sent
                && matches!(
                    error,
                    McpError::ProcessTerminated(
                        ProcessTermination::Cancelled | ProcessTermination::TimedOut
                    )
                )
            {
                let mut notification = serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": {"requestId": request_id},
                }))
                .expect("the cancellation notification is serializable");
                notification.push(b'\n');
                // Cleanup is bounded independently of the already cancelled request.
                // A failed write cannot make the original call safe to repeat.
                let _ = process.write(
                    &notification,
                    MCP_CANCELLATION_WRITE_TIMEOUT,
                    &ProcessCancellation::default(),
                );
            }
            if !matches!(error, McpError::Protocol { .. }) {
                let _ = process.close();
            }
        }
        result.map_err(|error| {
            if !possibly_dispatched {
                // Core treats a timed-out manual effect as potentially applied.
                // A zero-byte write proves that this request never left.
                if method == "tools/call"
                    && self.identity.preview_port().is_none()
                    && matches!(
                        error,
                        McpError::ProcessTerminated(ProcessTermination::TimedOut)
                    )
                {
                    return McpError::StdioTimeoutBeforeDispatch;
                }
                return error;
            }
            if self.identity.preview_port().is_some() && is_effect_method(method) {
                return McpError::PreviewOutcomeUnknown;
            }
            // A matching JSON-RPC error is a terminal reply. A broken pipe,
            // timeout or invalid reply after dispatch leaves the effect unknown.
            if method == "tools/call" && !matches!(error, McpError::Protocol { .. }) {
                McpError::StdioOutcomeUnknown(Box::new(error))
            } else {
                error
            }
        })
    }

    fn remote_request(
        &mut self,
        method: &str,
        request_id: &str,
        request_value: &Value,
        encoded: &[u8],
        parameter_headers: &[(String, String)],
    ) -> Result<McpResponse, McpError> {
        let response =
            self.remote_exchange(method, Some(request_value), encoded, parameter_headers)?;
        let protocol_version = self.identity.protocol_version();
        if protocol_version == McpProtocolVersion::V2025_11_25 && method != "initialize" {
            self.check_response_session(method, response.session_id.as_ref())?;
        }
        let RemoteHttpResponse {
            status,
            content_type,
            mut body,
            session_id,
        } = response;
        if status == 401
            && self
                .remote
                .as_ref()
                .is_some_and(|remote| remote.oauth_grant_id.is_some())
        {
            return Err(remote_unauthorized_error(method));
        }
        let remote = self
            .remote
            .as_ref()
            .expect("remote identity has remote transport");
        let session_for_redaction = if method == "initialize" {
            session_id.as_ref()
        } else {
            remote.session_id.as_ref()
        };
        let mut terminal = match content_type.as_deref() {
            Some("application/json") => {
                let mut encoded = Vec::new();
                body.as_reader()
                    .take((MCP_HTTP_RESPONSE_BYTES + 1) as u64)
                    .read_to_end(&mut encoded)
                    .map_err(|_| {
                        remote_response_error_with_detail(method, MCP_UNKNOWN_REASON_INCOMPLETE)
                    })?;
                if encoded.len() > MCP_HTTP_RESPONSE_BYTES {
                    return Err(remote_response_error_with_detail(
                        method,
                        MCP_UNKNOWN_REASON_RECEIVE_LIMIT,
                    ));
                }
                let message: Value = serde_json::from_slice(&encoded).map_err(|_| {
                    remote_response_error_with_detail(method, MCP_UNKNOWN_REASON_INVALID_RESPONSE)
                })?;
                parse_remote_rpc_response(
                    message,
                    request_id,
                    remote.credential.as_ref(),
                    session_for_redaction,
                )
            }
            Some("text/event-stream") => read_sse_terminal(
                body.as_reader(),
                request_id,
                remote.credential.as_ref(),
                session_for_redaction,
                &mut self.catalog,
            ),
            _ => {
                return Err(remote_response_error_with_detail(
                    method,
                    MCP_UNKNOWN_REASON_INVALID_RESPONSE,
                ));
            }
        }
        .map_err(|error| match error {
            McpError::Protocol { .. } => error,
            McpError::RemoteOutcomeUnknown { .. } if is_effect_method(method) => error,
            _ => remote_response_error_with_detail(method, MCP_UNKNOWN_REASON_INVALID_RESPONSE),
        })?;
        let Some(terminal) = terminal.take() else {
            return Err(remote_response_error_with_detail(
                method,
                MCP_UNKNOWN_REASON_INCOMPLETE,
            ));
        };
        verify_remote_response_status(method, status)?;
        Ok(McpResponse {
            result: terminal,
            session_id: if method == "initialize" {
                session_id
            } else {
                None
            },
        })
    }

    fn remote_notification(&mut self, method: &str) -> Result<(), McpError> {
        let request = json!({"jsonrpc": "2.0", "method": method});
        let encoded =
            serde_json::to_vec(&request).map_err(|error| McpError::Json(error.to_string()))?;
        if encoded.len() > MCP_HTTP_REQUEST_BYTES {
            return Err(McpError::RequestTooLarge);
        }
        let mut response = self.remote_exchange(method, None, &encoded, &[])?;
        if response.status == 401
            && self
                .remote
                .as_ref()
                .is_some_and(|remote| remote.oauth_grant_id.is_some())
        {
            return Err(remote_unauthorized_error(method));
        }
        if self.identity.protocol_version() == McpProtocolVersion::V2025_11_25 {
            self.check_response_session(method, response.session_id.as_ref())?;
        }
        if response.status != 202 {
            return Err(remote_response_error(method));
        }
        let mut probe = [0u8; 1];
        if response
            .body
            .as_reader()
            .take(1)
            .read(&mut probe)
            .map_err(|_| remote_response_error(method))?
            != 0
        {
            return Err(remote_response_error(method));
        }
        Ok(())
    }

    fn stdio_notification(&mut self, method: &str) -> Result<(), McpError> {
        let mut encoded = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": method,
        }))
        .map_err(|error| McpError::Json(error.to_string()))?;
        encoded.push(b'\n');
        if encoded.len() > MCP_STDIO_CAPTURE_BYTES {
            return Err(McpError::RequestTooLarge);
        }
        let process = self
            .process
            .as_mut()
            .ok_or(McpError::LegacySessionUnavailable)?;
        process.write(&encoded, self.timeout, &self.cancellation)?;
        Ok(())
    }

    fn check_response_session(
        &self,
        method: &str,
        response_session_id: Option<&McpSessionId>,
    ) -> Result<(), McpError> {
        let current = self
            .remote
            .as_ref()
            .expect("remote identity has remote transport")
            .session_id
            .as_ref();
        if response_session_id.is_some_and(|received| {
            current.is_none_or(|current| current.expose() != received.expose())
        }) {
            return Err(remote_response_error_with_detail(
                method,
                MCP_UNKNOWN_REASON_INVALID_RESPONSE,
            ));
        }
        Ok(())
    }

    fn remote_exchange(
        &self,
        method: &str,
        request_value: Option<&Value>,
        encoded: &[u8],
        parameter_headers: &[(String, String)],
    ) -> Result<RemoteHttpResponse, McpError> {
        let remote = self
            .remote
            .as_ref()
            .expect("remote identity has remote transport");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| McpError::ClockBeforeEpoch)?
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        if now >= remote.egress_expires_at_unix_ms {
            return Err(McpError::RemoteEgressExpired {
                expires_at_unix_ms: remote.egress_expires_at_unix_ms,
            });
        }
        if self.cancellation.is_cancelled() {
            return Err(McpError::RemoteCancelled);
        }
        if encoded.len() > MCP_HTTP_REQUEST_BYTES {
            return Err(McpError::RequestTooLarge);
        }
        let timeout = self.timeout;
        if timeout.is_zero() {
            return Err(McpError::RemoteTimeoutBeforeDispatch);
        }
        let socket_cancellation = self.cancellation.socket_cancellation();
        let config_builder = ureq::Agent::config_builder()
            .https_only(true)
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .max_response_header_size(MCP_HTTP_HEADER_BYTES)
            .timeout_resolve(Some(MCP_HTTP_RESOLVE_TIMEOUT.min(timeout)))
            .timeout_connect(Some(MCP_HTTP_CONNECT_TIMEOUT.min(timeout)))
            .timeout_global(Some(timeout));
        #[cfg(feature = "test-support")]
        let config_builder = if let Some(certificate) = test_tls_root_for_endpoint(&remote.endpoint)
        {
            config_builder.tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(ureq::tls::RootCerts::from([certificate]))
                    .build(),
            )
        } else {
            config_builder
        };
        let config = config_builder.build();
        // A fresh Agent and cancellation token per request prevent a timed out
        // exchange from leaving stale cancellation attached to a later call.
        let transport_ready = Arc::new(AtomicBool::new(false));
        let connector = McpConnectProofConnector {
            inner: ()
                .chain(AbortableTcpConnector::new(
                    socket_cancellation,
                    MCP_HTTP_IDLE_TIMEOUT,
                ))
                .chain(RustlsConnector::default()),
            transport_ready: Arc::clone(&transport_ready),
        };
        let resolver = if remote.require_public_addresses {
            RemoteResolver::Public(PublicAddressResolver::default())
        } else {
            RemoteResolver::Configured(DefaultResolver::default())
        };
        let agent = ureq::Agent::with_parts(config, connector, resolver);
        let mut http = agent
            .post(&remote.endpoint)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        match self.identity.protocol_version() {
            McpProtocolVersion::V2026_07_28 => {
                http = http
                    .header("MCP-Protocol-Version", MCP_PROTOCOL_VERSION)
                    .header("Mcp-Method", method);
            }
            McpProtocolVersion::V2025_11_25 if method != "initialize" => {
                http = http.header("MCP-Protocol-Version", MCP_LEGACY_PROTOCOL_VERSION);
                if let Some(session_id) = &remote.session_id {
                    http = http.header("MCP-Session-Id", session_id.expose());
                }
            }
            McpProtocolVersion::V2025_11_25 => {}
        }
        if let Some(credential) = &remote.credential {
            http = http.header("Authorization", &format!("Bearer {}", credential.expose()));
        }
        if matches!(method, "tools/call" | "resources/read" | "prompts/get") {
            let key = if method == "resources/read" {
                "uri"
            } else {
                "name"
            };
            let tool_name = request_value
                .and_then(|request| {
                    request
                        .get("params")
                        .and_then(|params| params.get(key))
                        .and_then(Value::as_str)
                })
                .ok_or(McpError::InvalidArguments)?;
            if self.identity.protocol_version() == McpProtocolVersion::V2026_07_28 {
                let name = encode_header_text(tool_name);
                if name.len() > MCP_HTTP_PARAMETER_HEADER_VALUE_BYTES {
                    return Err(McpError::RequestTooLarge);
                }
                http = http.header("Mcp-Name", &name);
            }
            for (name, value) in parameter_headers {
                http = http.header(name, value);
            }
        }
        let response = http.send(encoded);
        let response = match response {
            Ok(response) => response,
            Err(_) => {
                return Err(if !is_effect_method(method) {
                    McpError::RemoteTransport
                } else if transport_ready.load(Ordering::SeqCst) {
                    McpError::RemoteOutcomeUnknown {
                        detail: MCP_UNKNOWN_REASON_GENERIC,
                    }
                } else if self.cancellation.is_cancelled() {
                    McpError::RemoteCancelled
                } else {
                    McpError::RemoteTransport
                });
            }
        };
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(ureq::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
            });
        let session_id = if self.identity.protocol_version() == McpProtocolVersion::V2025_11_25 {
            response_session_id(response.headers()).map_err(|_| {
                remote_response_error_with_detail(method, MCP_UNKNOWN_REASON_INVALID_RESPONSE)
            })?
        } else {
            None
        };
        Ok(RemoteHttpResponse {
            status,
            content_type,
            body: response.into_body(),
            session_id,
        })
    }

    fn read_request_digest(&self, method: &str, request: &Value) -> Result<IntentDigest, McpError> {
        let normalized_arguments =
            serde_json::to_string(request).map_err(|error| McpError::Json(error.to_string()))?;
        let tool_call_id = ToolCallId::new(format!("mcp-read:{method}"))
            .map_err(|error| McpError::InvalidIntent(error.to_string()))?;
        let effect_id = EffectId::new(format!("mcp-read:{method}"))
            .map_err(|error| McpError::InvalidIntent(error.to_string()))?;
        let principal = ToolPrincipal::new(
            ToolPrincipalKind::Mcp,
            self.identity.id.clone(),
            self.workspace.binding().workspace_id().clone(),
        )
        .map_err(|error| McpError::InvalidIntent(error.to_string()))?;
        ToolIntent::new(
            tool_call_id,
            principal,
            method,
            normalized_arguments,
            Vec::new(),
            Vec::new(),
            vec![PlannedEffect::new(effect_id, EffectRecovery::SafeRetry)],
        )
        .map(|intent| intent.digest().clone())
        .map_err(|error| McpError::InvalidIntent(error.to_string()))
    }
}

/// The complete selected, redacted text of a long MCP result and its binding.
#[derive(PartialEq, Eq)]
pub struct CompleteMcpResult {
    pub text: String,
    pub source: McpResultMetadata,
}

impl fmt::Debug for CompleteMcpResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CompleteMcpResult")
            .field("text_bytes", &self.text.len())
            .field("representation", &self.source.representation)
            .finish()
    }
}

/// The bounded effect return and, for long complete results, the selected text.
#[derive(PartialEq, Eq)]
pub struct McpCompletion {
    pub returned: ToolHandlerReturn,
    pub complete_result: Option<CompleteMcpResult>,
}

impl fmt::Debug for McpCompletion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpCompletion")
            .field("effect_id", self.returned.effect_id())
            .field("outcome", &self.returned.outcome())
            .field("complete_result", &self.complete_result)
            .finish()
    }
}

pub struct McpEffectExecutor {
    client: McpClient,
    bindings: BTreeMap<String, McpToolBinding>,
}

impl McpEffectExecutor {
    pub fn new(
        client: McpClient,
        bindings: impl IntoIterator<Item = McpToolBinding>,
    ) -> Result<Self, McpError> {
        let mut executor = Self {
            client,
            bindings: BTreeMap::new(),
        };
        executor.replace_bindings(bindings)?;
        Ok(executor)
    }

    pub fn tools_changed(&self) -> bool {
        self.client.catalog.tools_changed
    }

    pub fn needs_tool_refresh(&mut self) -> Result<bool, McpError> {
        self.client.drain_notifications()?;
        Ok(self.tools_changed()
            || self
                .client
                .capabilities()
                .get("tools")
                .and_then(|tools| tools.get("listChanged"))
                .and_then(Value::as_bool)
                == Some(true))
    }

    /// Reuse the live process or HTTP session for the owner's bounded discovery pass.
    pub fn discovery_client(&mut self) -> &mut McpClient {
        self.client.catalog.tools_changed = false;
        &mut self.client
    }

    pub fn replace_bindings(
        &mut self,
        bindings: impl IntoIterator<Item = McpToolBinding>,
    ) -> Result<(), McpError> {
        if self.tools_changed() {
            return Err(McpError::InvalidResponse("MCP tools changed while listing"));
        }
        let mut indexed = BTreeMap::new();
        for binding in bindings {
            if binding.server_id != self.client.identity.id {
                return Err(McpError::InvalidConfiguration(
                    "MCP binding names a different server",
                ));
            }
            match indexed.entry(binding.tool_name.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(binding);
                }
                Entry::Occupied(_) => {
                    return Err(McpError::InvalidConfiguration(
                        "MCP tool binding is duplicated",
                    ));
                }
            }
        }
        self.bindings = indexed;
        Ok(())
    }

    /// Bind the current owner dispatch's cancellation handle. This does not reopen a closed stream.
    pub fn set_cancellation(&mut self, cancellation: ProcessCancellation) {
        self.client.cancellation = cancellation;
    }

    /// Update a bound OAuth token before one remote effect dispatch.
    pub fn set_oauth_credential(
        &mut self,
        credential: McpBearerCredential,
    ) -> Result<(), McpError> {
        self.client.replace_oauth_credential(credential)
    }

    fn binding_for_intent(
        &self,
        intent: &ToolIntent,
        effect: &PlannedEffect,
    ) -> Result<(&McpToolBinding, BoundToolCall), McpError> {
        let call: BoundToolCall = serde_json::from_str(intent.normalized_arguments())
            .map_err(|_| McpError::IntentMismatch)?;
        if !call.arguments.is_object() {
            return Err(McpError::IntentMismatch);
        }
        let binding = self
            .bindings
            .get(&call.name)
            .ok_or(McpError::UnknownToolBinding)?;
        let expected = binding.intent(
            self.client.workspace.binding().workspace_id().clone(),
            intent.tool_call_id().clone(),
            effect.effect_id().clone(),
            call.arguments.clone(),
        )?;
        if &expected != intent || expected.effect() != effect {
            return Err(McpError::IntentMismatch);
        }
        Ok((binding, call))
    }
    /// Execute the bound call while preserving typed transport errors for the product owner.
    pub fn execute(&mut self, dispatch: EffectDispatch) -> Result<ToolHandlerReturn, McpError> {
        self.execute_with_completion(dispatch)
            .map(|completion| completion.returned)
    }

    /// Execute once and retain the complete selected text when it exceeds the inline budget.
    pub fn execute_with_completion(
        &mut self,
        dispatch: EffectDispatch,
    ) -> Result<McpCompletion, McpError> {
        self.client.drain_notifications()?;
        let request = dispatch.request();
        let (binding, call) = self.binding_for_intent(request.intent(), request.effect())?;
        let tool_name = binding.tool_name.clone();
        let sensitivity = binding.result_sensitivity;
        let header_bindings = binding.header_bindings.clone();
        let method = binding.method;
        let (outcome, result, selected) = if binding.is_catalog_method() {
            self.client.catalog_request(
                method,
                call.arguments,
                request.intent().digest(),
                sensitivity,
            )?
        } else {
            if self.tools_changed() {
                return Err(McpError::InvalidIntent(
                    "MCP tool list changed. Start a new turn to refresh it.".into(),
                ));
            }
            self.client.call_tool(
                request.intent().digest(),
                &tool_name,
                call.arguments,
                sensitivity,
                &header_bindings,
            )?
        };
        let complete_result = selected.map(|selected| {
            let binding = self
                .bindings
                .get(&tool_name)
                .expect("the verified MCP binding remains present during the call");
            CompleteMcpResult {
                text: selected.text,
                source: binding.result_source(selected.representation),
            }
        });
        Ok(McpCompletion {
            returned: ToolHandlerReturn::new(request.effect().effect_id().clone(), outcome, result),
            complete_result,
        })
    }
}

impl EffectExecutor for McpEffectExecutor {
    fn execute(&mut self, dispatch: EffectDispatch) -> Result<ToolHandlerReturn, RuntimePortError> {
        McpEffectExecutor::execute(self, dispatch).map_err(runtime_error)
    }

    fn cancel(
        &mut self,
        request: EffectCancellationRequest,
    ) -> Result<EffectOutcome, RuntimePortError> {
        self.binding_for_intent(request.intent(), request.effect())
            .map_err(runtime_error)?;
        self.client.cancellation.cancel();
        if let Some(process) = &mut self.client.process {
            process
                .close()
                .map_err(|error| runtime_error(error.into()))?;
        }
        Ok(EffectOutcome::OutcomeUnknown)
    }
}

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BoundToolCall {
    name: String,
    arguments: Value,
}

fn request_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MCP_PROTOCOL_VERSION,
        "io.modelcontextprotocol/clientInfo": {
            "name": MCP_CLIENT_NAME,
            "version": MCP_CLIENT_VERSION,
        },
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

fn parse_rpc_response(response: Value, request_id: &str) -> Result<Option<Value>, McpError> {
    let object = response.as_object().ok_or(McpError::InvalidResponse(
        "JSON-RPC response is not an object",
    ))?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(McpError::InvalidResponse("JSON-RPC version is not 2.0"));
    }
    if !object.contains_key("id") {
        if object
            .get("method")
            .and_then(Value::as_str)
            .is_some_and(|method| method.starts_with("notifications/"))
            && !object.contains_key("result")
            && !object.contains_key("error")
            && object.get("params").is_none_or(Value::is_object)
        {
            return Ok(None);
        }
        return Err(McpError::InvalidResponse("invalid JSON-RPC notification"));
    }
    if object.get("id").and_then(Value::as_str) != Some(request_id) {
        return Err(McpError::InvalidResponse("JSON-RPC response id changed"));
    }
    if object.contains_key("method")
        || object.contains_key("result") == object.contains_key("error")
    {
        return Err(McpError::InvalidResponse(
            "response must contain exactly one result or error",
        ));
    }
    if let Some(error) = object.get("error") {
        let error = error
            .as_object()
            .ok_or(McpError::InvalidResponse("JSON-RPC error is not an object"))?;
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .ok_or(McpError::InvalidResponse("JSON-RPC error code is invalid"))?;
        let message =
            error
                .get("message")
                .and_then(Value::as_str)
                .ok_or(McpError::InvalidResponse(
                    "JSON-RPC error message is invalid",
                ))?;
        return Err(McpError::Protocol {
            code,
            message: message.to_owned(),
        });
    }
    object
        .get("result")
        .cloned()
        .ok_or(McpError::InvalidResponse("JSON-RPC result is missing"))
        .map(Some)
}

fn complete_result(
    response: Value,
    protocol_version: McpProtocolVersion,
) -> Result<Map<String, Value>, McpError> {
    let result = response
        .as_object()
        .ok_or(McpError::InvalidResponse("MCP result is not an object"))?;
    if protocol_version == McpProtocolVersion::V2026_07_28 {
        let result_type = result
            .get("resultType")
            .and_then(Value::as_str)
            .ok_or(McpError::InvalidResponse("MCP resultType is missing"))?;
        if result_type != "complete" {
            return Err(McpError::UnsupportedResultType(result_type.to_owned()));
        }
    }
    Ok(result.clone())
}

fn parse_tool(value: &Value, remote: bool) -> Result<McpTool, McpError> {
    let object = value.as_object().ok_or(McpError::InvalidResponse(
        "tool definition is not an object",
    ))?;
    let name = required_string(object.get("name"), "tool name")?;
    let title = optional_string(object.get("title"), "tool title")?;
    let description = optional_string(object.get("description"), "tool description")?;
    let input_schema = object
        .get("inputSchema")
        .and_then(Value::as_object)
        .cloned()
        .ok_or(McpError::InvalidResponse(
            "tool inputSchema is not an object",
        ))?;
    let output_schema = object.get("outputSchema").cloned();
    let header_bindings = if remote {
        compile_header_bindings(&Value::Object(input_schema.clone()))?
    } else {
        Vec::new()
    };
    Ok(McpTool {
        name,
        title,
        description,
        input_schema,
        output_schema,
        header_bindings,
    })
}

fn compile_header_bindings(schema: &Value) -> Result<Vec<McpHeaderBinding>, McpError> {
    let mut bindings = Vec::new();
    let mut names = std::collections::HashSet::new();
    let mut path = Vec::new();
    collect_header_bindings(schema, &mut path, &mut names, &mut bindings)?;
    bindings.sort_by(|left, right| {
        left.suffix
            .to_ascii_lowercase()
            .cmp(&right.suffix.to_ascii_lowercase())
            .then_with(|| left.property_path.cmp(&right.property_path))
    });
    if bindings.len() > MCP_HTTP_PARAMETER_HEADER_COUNT {
        return Err(McpError::InvalidHeaderAnnotation);
    }
    Ok(bindings)
}

fn collect_header_bindings(
    schema: &Value,
    path: &mut Vec<String>,
    names: &mut std::collections::HashSet<String>,
    bindings: &mut Vec<McpHeaderBinding>,
) -> Result<(), McpError> {
    let Some(object) = schema.as_object() else {
        return Ok(());
    };
    if let Some(annotation) = object.get("x-mcp-header") {
        let suffix = annotation
            .as_str()
            .ok_or(McpError::InvalidHeaderAnnotation)?;
        if path.is_empty()
            || !valid_header_token(suffix)
            || !names.insert(suffix.to_ascii_lowercase())
            || object.keys().any(|key| {
                matches!(
                    key.as_str(),
                    "$ref"
                        | "allOf"
                        | "oneOf"
                        | "anyOf"
                        | "not"
                        | "if"
                        | "then"
                        | "else"
                        | "items"
                        | "prefixItems"
                        | "contains"
                        | "patternProperties"
                        | "additionalProperties"
                        | "dependencies"
                        | "dependentSchemas"
                )
            })
            || !matches!(
                object.get("type").and_then(Value::as_str),
                Some("string" | "integer" | "boolean")
            )
        {
            return Err(McpError::InvalidHeaderAnnotation);
        }
        bindings.push(McpHeaderBinding {
            property_path: path.clone(),
            suffix: suffix.to_owned(),
        });
    }
    for (key, value) in object {
        if key == "properties" {
            let properties = value.as_object().ok_or_else(|| {
                if contains_header_annotation(value) {
                    McpError::InvalidHeaderAnnotation
                } else {
                    McpError::InvalidResponse("tool schema properties is not an object")
                }
            })?;
            for (name, property_schema) in properties {
                path.push(name.clone());
                collect_header_bindings(property_schema, path, names, bindings)?;
                path.pop();
            }
        } else if key != "x-mcp-header" && contains_header_annotation(value) {
            return Err(McpError::InvalidHeaderAnnotation);
        }
    }
    Ok(())
}

fn contains_header_annotation(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            object.contains_key("x-mcp-header") || object.values().any(contains_header_annotation)
        }
        Value::Array(values) => values.iter().any(contains_header_annotation),
        _ => false,
    }
}

fn valid_header_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MCP_HTTP_HEADER_SUFFIX_BYTES
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | 0x27
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn values_for_headers(
    arguments: &Value,
    bindings: &[McpHeaderBinding],
) -> Result<Vec<(String, String)>, McpError> {
    let Some(arguments) = arguments.as_object() else {
        return Err(McpError::InvalidArguments);
    };
    let mut headers = Vec::with_capacity(bindings.len());
    let mut total_bytes = 0usize;
    for binding in bindings {
        let mut current = arguments;
        let mut value = None;
        for (index, segment) in binding.property_path.iter().enumerate() {
            let Some(next) = current.get(segment) else {
                value = None;
                break;
            };
            if index + 1 == binding.property_path.len() {
                value = Some(next);
            } else if let Some(object) = next.as_object() {
                current = object;
            } else {
                value = None;
                break;
            }
        }
        let Some(value) = value.filter(|value| !value.is_null()) else {
            continue;
        };
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Bool(value) => value.to_string(),
            Value::Number(value)
                if value.is_i64()
                    && value
                        .as_i64()
                        .is_some_and(|number| number.unsigned_abs() <= 9_007_199_254_740_991) =>
            {
                value.to_string()
            }
            Value::Number(value)
                if value.is_u64()
                    && value
                        .as_u64()
                        .is_some_and(|number| number <= 9_007_199_254_740_991) =>
            {
                value.to_string()
            }
            _ => return Err(McpError::InvalidArguments),
        };
        let name = format!("Mcp-Param-{}", binding.suffix);
        let value = encode_header_text(&text);
        total_bytes = total_bytes
            .checked_add(name.len() + value.len())
            .ok_or(McpError::InvalidArguments)?;
        if value.len() > MCP_HTTP_PARAMETER_HEADER_VALUE_BYTES
            || total_bytes > MCP_HTTP_OUTBOUND_HEADER_BYTES
        {
            return Err(McpError::InvalidArguments);
        }
        headers.push((name, value));
    }
    Ok(headers)
}

fn encode_header_text(value: &str) -> String {
    let safe = value.bytes().all(|byte| matches!(byte, 0x20..=0x7e));
    let boundary_whitespace = value
        .as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_whitespace())
        || value
            .as_bytes()
            .last()
            .is_some_and(|byte| byte.is_ascii_whitespace());
    let sentinel = value.starts_with("=?base64?") && value.ends_with("?=");
    if safe && !boundary_whitespace && !sentinel {
        value.to_owned()
    } else {
        format!("=?base64?{}?=", BASE64.encode(value.as_bytes()))
    }
}

fn parse_remote_rpc_response(
    response: Value,
    request_id: &str,
    credential: Option<&McpSecret>,
    session_id: Option<&McpSessionId>,
) -> Result<Option<Value>, McpError> {
    match parse_rpc_response(response, request_id) {
        Ok(Some(mut result)) => {
            let secrets = remote_secrets(credential, session_id);
            if !secrets.is_empty() && !redact_secret(&mut result, &secrets) {
                return Err(McpError::InvalidResponse(
                    "remote response could not be safely redacted",
                ));
            }
            Ok(Some(result))
        }
        Ok(None) => Ok(None),
        Err(McpError::Protocol { code, message }) => {
            let secrets = remote_secrets(credential, session_id);
            let message = redact_text(&message, &secrets);
            Err(McpError::Protocol { code, message })
        }
        Err(error) => Err(error),
    }
}

fn remote_secrets<'a>(
    credential: Option<&'a McpSecret>,
    session_id: Option<&'a McpSessionId>,
) -> Vec<&'a str> {
    let mut secrets = Vec::with_capacity(2);
    if let Some(credential) = credential {
        secrets.push(credential.expose());
    }
    if let Some(session_id) = session_id {
        secrets.push(session_id.expose());
    }
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets
}

fn redact_secret(value: &mut Value, secrets: &[&str]) -> bool {
    match value {
        Value::String(text) => {
            if secrets
                .iter()
                .any(|secret| !secret.is_empty() && text.contains(secret))
            {
                *text = redact_text(text, secrets);
            }
            true
        }
        Value::Array(values) => values.iter_mut().all(|value| redact_secret(value, secrets)),
        Value::Object(values) => {
            let entries = std::mem::take(values);
            let mut redacted = Map::new();
            for (key, mut value) in entries {
                if !redact_secret(&mut value, secrets) {
                    return false;
                }
                let key = redact_text(&key, secrets);
                if redacted.insert(key, value).is_some() {
                    return false;
                }
            }
            *values = redacted;
            true
        }
        _ => true,
    }
}

fn redact_text(text: &str, secrets: &[&str]) -> String {
    secrets.iter().fold(text.to_owned(), |text, secret| {
        if secret.is_empty() || !text.contains(secret) {
            text
        } else {
            text.replace(secret, "[redacted]")
        }
    })
}

fn is_effect_method(method: &str) -> bool {
    matches!(
        method,
        "tools/call" | "resources/list" | "resources/read" | "prompts/list" | "prompts/get"
    )
}

fn remote_response_error(method: &str) -> McpError {
    remote_response_error_with_detail(method, MCP_UNKNOWN_REASON_GENERIC)
}

fn remote_response_error_with_detail(method: &str, detail: &'static str) -> McpError {
    if is_effect_method(method) {
        McpError::RemoteOutcomeUnknown { detail }
    } else {
        McpError::RemoteTransport
    }
}

fn remote_tool_result_error(error: McpError) -> McpError {
    let detail = match error {
        McpError::UnsupportedResultType(_) | McpError::UnsupportedContent(_) => {
            MCP_UNKNOWN_REASON_UNSUPPORTED_TOOL_RESULT
        }
        _ => MCP_UNKNOWN_REASON_INVALID_RESPONSE,
    };
    McpError::RemoteOutcomeUnknown { detail }
}

fn remote_unauthorized_error(method: &str) -> McpError {
    if is_effect_method(method) {
        McpError::RemoteUnauthorizedOutcomeUnknown
    } else {
        McpError::RemoteUnauthorized
    }
}

fn verify_remote_response_status(method: &str, status: u16) -> Result<(), McpError> {
    if status == 200 {
        Ok(())
    } else {
        Err(remote_response_error(method))
    }
}

fn response_session_id(headers: &ureq::http::HeaderMap) -> Result<Option<McpSessionId>, McpError> {
    let mut values = headers.get_all("MCP-Session-Id").iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(McpError::InvalidSessionId);
    }
    McpSessionId::from_header(value).map(Some)
}

fn read_sse_terminal(
    reader: impl Read,
    request_id: &str,
    credential: Option<&McpSecret>,
    session_id: Option<&McpSessionId>,
    catalog: &mut catalog::Catalog,
) -> Result<Option<Value>, McpError> {
    let mut reader = BufReader::new(reader.take((MCP_HTTP_RESPONSE_BYTES + 1) as u64));
    let mut total = 0usize;
    let mut line = Vec::new();
    let mut data = Vec::new();
    let mut skip_lf_after_cr = false;
    let mut first_line = true;
    loop {
        let read = read_sse_line(&mut reader, &mut line, &mut skip_lf_after_cr).map_err(|_| {
            McpError::RemoteOutcomeUnknown {
                detail: MCP_UNKNOWN_REASON_INCOMPLETE,
            }
        })?;
        if read == 0 {
            return Err(McpError::RemoteOutcomeUnknown {
                detail: MCP_UNKNOWN_REASON_INCOMPLETE,
            });
        }
        total = total
            .checked_add(read)
            .ok_or(McpError::RemoteOutcomeUnknown {
                detail: MCP_UNKNOWN_REASON_RECEIVE_LIMIT,
            })?;
        if total > MCP_HTTP_RESPONSE_BYTES {
            return Err(McpError::RemoteOutcomeUnknown {
                detail: MCP_UNKNOWN_REASON_RECEIVE_LIMIT,
            });
        }
        if first_line {
            first_line = false;
            if line.starts_with(b"\xEF\xBB\xBF") {
                line.drain(..3);
            }
        }
        let line = std::str::from_utf8(&line).map_err(|_| McpError::RemoteOutcomeUnknown {
            detail: MCP_UNKNOWN_REASON_INVALID_RESPONSE,
        })?;
        if line.is_empty() {
            if !data.is_empty() {
                let joined = data.join("\n");
                data.clear();
                let message: Value =
                    serde_json::from_str(&joined).map_err(|_| McpError::RemoteOutcomeUnknown {
                        detail: MCP_UNKNOWN_REASON_INVALID_RESPONSE,
                    })?;
                let method = message
                    .get("method")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(response) =
                    parse_remote_rpc_response(message, request_id, credential, session_id)?
                {
                    return Ok(Some(response));
                }
                if let Some(method) = method {
                    catalog.notice(&method);
                }
            }
        } else if line.starts_with(':') {
            continue;
        } else if let Some((field, value)) = line.split_once(':') {
            let value = value.strip_prefix(' ').unwrap_or(value);
            if field == "data" {
                data.push(value.to_owned());
            }
        } else if line == "data" {
            data.push(String::new());
        }
    }
}

fn read_sse_line(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    skip_lf_after_cr: &mut bool,
) -> std::io::Result<usize> {
    line.clear();
    let mut total = 0usize;
    if *skip_lf_after_cr {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            *skip_lf_after_cr = false;
            return Ok(0);
        }
        if buffer[0] == b'\n' {
            reader.consume(1);
            total += 1;
        }
        *skip_lf_after_cr = false;
    }
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(if line.is_empty() { 0 } else { total });
        }
        let terminator = buffer
            .iter()
            .position(|byte| *byte == b'\r' || *byte == b'\n');
        if let Some(index) = terminator {
            let is_cr = buffer[index] == b'\r';
            line.extend_from_slice(&buffer[..index]);
            reader.consume(index + 1);
            total = total.saturating_add(index + 1);
            *skip_lf_after_cr = is_cr;
            return Ok(total);
        }
        let length = buffer.len();
        line.extend_from_slice(buffer);
        reader.consume(length);
        total = total.saturating_add(length);
    }
}

struct SelectedMcpResult {
    text: String,
    representation: McpResultRepresentation,
}

impl fmt::Debug for SelectedMcpResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SelectedMcpResult")
            .field("text_bytes", &self.text.len())
            .field("representation", &self.representation)
            .finish()
    }
}

fn parse_call_result(
    response: Value,
    protocol_version: McpProtocolVersion,
    sensitivity: ToolResultSensitivity,
) -> Result<(EffectOutcome, ToolResult, Option<SelectedMcpResult>), McpError> {
    let result = complete_result(response, protocol_version)?;
    let is_error = result
        .get("isError")
        .map(|value| {
            value
                .as_bool()
                .ok_or(McpError::InvalidResponse("isError is not a boolean"))
        })
        .transpose()?
        .unwrap_or(false);
    let texts = result
        .get("content")
        .map(parse_text_content)
        .transpose()?
        .unwrap_or_default();
    let (tool_result, selected) = if let Some(structured) = result.get("structuredContent") {
        let encoded =
            serde_json::to_string(structured).map_err(|error| McpError::Json(error.to_string()))?;
        if encoded.len() > MAX_TOOL_RESULT_BYTES {
            let preview = ToolResult::text(
                bounded_mcp_preview(
                    &encoded,
                    "MCP structuredContent JSON text preview incomplete (not complete JSON)",
                ),
                sensitivity,
                ToolResultInjectionBoundary::UntrustedExternal,
            )?;
            (
                preview,
                Some(SelectedMcpResult {
                    text: encoded,
                    representation: McpResultRepresentation::StructuredJson,
                }),
            )
        } else {
            (
                ToolResult::json(
                    encoded,
                    sensitivity,
                    ToolResultInjectionBoundary::UntrustedExternal,
                )?,
                None,
            )
        }
    } else {
        if !result.contains_key("content") {
            return Err(McpError::InvalidResponse(
                "tool result has neither content nor structuredContent",
            ));
        }
        let text = texts.join("\n");
        if text.len() > MAX_TOOL_RESULT_BYTES {
            let preview = ToolResult::text(
                bounded_mcp_preview(&text, "MCP text result preview incomplete"),
                sensitivity,
                ToolResultInjectionBoundary::UntrustedExternal,
            )?;
            (
                preview,
                Some(SelectedMcpResult {
                    text,
                    representation: McpResultRepresentation::Utf8Text,
                }),
            )
        } else {
            (
                ToolResult::text(
                    text,
                    sensitivity,
                    ToolResultInjectionBoundary::UntrustedExternal,
                )?,
                None,
            )
        }
    };
    Ok((
        if is_error {
            EffectOutcome::Failed
        } else {
            EffectOutcome::Applied
        },
        tool_result,
        selected,
    ))
}

fn bounded_mcp_preview(value: &str, label: &str) -> String {
    let original_bytes = value.len();
    let mut returned_bytes = original_bytes;
    loop {
        while !value.is_char_boundary(returned_bytes) {
            returned_bytes -= 1;
        }
        let omitted_bytes = original_bytes - returned_bytes;
        let marker = format!(
            "\n[{label}: original_bytes={original_bytes}, returned_bytes={returned_bytes}, omitted_bytes={omitted_bytes}]\n"
        );
        let prefix_limit = MAX_TOOL_RESULT_BYTES
            .checked_sub(marker.len())
            .expect("bounded MCP preview marker fits the ToolResult limit");
        if returned_bytes <= prefix_limit {
            let mut preview = String::with_capacity(returned_bytes + marker.len());
            preview.push_str(&value[..returned_bytes]);
            preview.push_str(&marker);
            return preview;
        }
        returned_bytes = prefix_limit;
    }
}

fn parse_text_content(value: &Value) -> Result<Vec<String>, McpError> {
    let content = value
        .as_array()
        .ok_or(McpError::InvalidResponse("tool content is not an array"))?;
    content
        .iter()
        .map(|item| {
            let object = item
                .as_object()
                .ok_or(McpError::InvalidResponse("tool content is not an object"))?;
            let kind = object
                .get("type")
                .and_then(Value::as_str)
                .ok_or(McpError::InvalidResponse("tool content type is missing"))?;
            if kind != "text" {
                return Err(McpError::UnsupportedContent(kind.to_owned()));
            }
            object
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or(McpError::InvalidResponse("tool text content is missing"))
        })
        .collect()
}

fn parse_implementation(value: &Value) -> Option<McpImplementation> {
    let object = value.as_object()?;
    Some(McpImplementation {
        name: object.get("name")?.as_str()?.to_owned(),
        version: object.get("version")?.as_str()?.to_owned(),
    })
}

struct LegacyInitializeInfo {
    capabilities: Map<String, Value>,
    server_info: McpImplementation,
    instructions: Option<String>,
}

fn parse_legacy_initialize_result(value: &Value) -> Result<LegacyInitializeInfo, McpError> {
    let result = value.as_object().ok_or(McpError::InvalidResponse(
        "MCP initialize result is not an object",
    ))?;
    if result.get("protocolVersion").and_then(Value::as_str) != Some(MCP_LEGACY_PROTOCOL_VERSION) {
        return Err(McpError::UnsupportedProtocolVersion);
    }
    let capabilities = result
        .get("capabilities")
        .and_then(Value::as_object)
        .cloned()
        .ok_or(McpError::InvalidResponse("capabilities is not an object"))?;
    let server_info = result
        .get("serverInfo")
        .and_then(parse_implementation)
        .filter(|info| !info.name.is_empty() && !info.version.is_empty())
        .ok_or(McpError::InvalidResponse("serverInfo is invalid"))?;
    let instructions = optional_string(result.get("instructions"), "instructions")?;
    Ok(LegacyInitializeInfo {
        capabilities,
        server_info,
        instructions,
    })
}

fn string_array(value: Option<&Value>, field: &'static str) -> Result<Vec<String>, McpError> {
    value
        .and_then(Value::as_array)
        .ok_or(McpError::InvalidResponse(field))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or(McpError::InvalidResponse(field))
        })
        .collect()
}

fn required_string(value: Option<&Value>, field: &'static str) -> Result<String, McpError> {
    let value = value
        .and_then(Value::as_str)
        .ok_or(McpError::InvalidResponse(field))?;
    if value.is_empty() {
        return Err(McpError::InvalidResponse(field));
    }
    Ok(value.to_owned())
}

fn optional_string(value: Option<&Value>, field: &'static str) -> Result<Option<String>, McpError> {
    value
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or(McpError::InvalidResponse(field))
        })
        .transpose()
}

fn runtime_error(error: McpError) -> RuntimePortError {
    RuntimePortError::new(error.to_string())
}

#[derive(Debug)]
pub enum McpError {
    InvalidConfiguration(&'static str),
    UntrustedWorkspace,
    InvalidArguments,
    InvalidIntent(String),
    IntentMismatch,
    UnknownToolBinding,
    RequestTooLarge,
    Process(ProcessExecutionError),
    ProcessTerminated(ProcessTermination),
    Json(String),
    InvalidResponse(&'static str),
    InvalidHeaderAnnotation,
    CredentialUnavailable,
    InvalidCredential,
    OAuthRequiresRemoteServer,
    OAuthWithStaticCredential,
    OAuthGrantChanged,
    InvalidSessionId,
    ClockBeforeEpoch,
    RemoteEgressExpired { expires_at_unix_ms: u64 },
    RemoteTimeoutBeforeDispatch,
    RemoteCancelled,
    RemoteTransport,
    RemoteOutcomeUnknown { detail: &'static str },
    PreviewOutcomeUnknown,
    StdioTimeoutBeforeDispatch,
    StdioOutcomeUnknown(Box<McpError>),
    RemoteUnauthorized,
    RemoteUnauthorizedOutcomeUnknown,
    LegacySessionUnavailable,
    Protocol { code: i64, message: String },
    UnsupportedProtocolVersion,
    UnsupportedResultType(String),
    UnsupportedContent(String),
    ToolResult(InvalidToolResult),
}

impl fmt::Display for McpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfiguration(detail) => write!(formatter, "invalid MCP config: {detail}"),
            Self::UntrustedWorkspace => {
                write!(formatter, "MCP execution requires a trusted Workspace")
            }
            Self::InvalidArguments => write!(formatter, "MCP tool arguments must be a JSON object"),
            Self::InvalidIntent(detail) => write!(formatter, "invalid MCP ToolIntent: {detail}"),
            Self::IntentMismatch => {
                write!(formatter, "MCP ToolIntent does not match its local binding")
            }
            Self::UnknownToolBinding => write!(formatter, "MCP ToolIntent has no local binding"),
            Self::RequestTooLarge => write!(formatter, "MCP request exceeds its byte bound"),
            Self::Process(error) => write!(formatter, "MCP stdio process failed: {error}"),
            Self::ProcessTerminated(termination) => {
                write!(formatter, "MCP stdio process terminated as {termination:?}")
            }
            Self::Json(detail) => write!(formatter, "invalid MCP JSON: {detail}"),
            Self::InvalidResponse(detail) => write!(formatter, "invalid MCP response: {detail}"),
            Self::InvalidHeaderAnnotation => write!(
                formatter,
                "invalid remote MCP x-mcp-header annotation; tool excluded"
            ),
            Self::CredentialUnavailable => {
                write!(formatter, "remote MCP credential is unavailable")
            }
            Self::InvalidCredential => write!(formatter, "remote MCP credential is invalid"),
            Self::OAuthRequiresRemoteServer => {
                write!(formatter, "OAuth credentials require a remote MCP server")
            }
            Self::OAuthWithStaticCredential => {
                write!(
                    formatter,
                    "OAuth cannot be combined with a static MCP credential"
                )
            }
            Self::OAuthGrantChanged => {
                write!(
                    formatter,
                    "OAuth credential belongs to a different MCP grant"
                )
            }
            Self::InvalidSessionId => write!(formatter, "remote MCP session id is invalid"),
            Self::ClockBeforeEpoch => write!(formatter, "system clock is before the Unix epoch"),
            Self::RemoteEgressExpired { expires_at_unix_ms } => write!(
                formatter,
                "remote MCP egress grant expired at {expires_at_unix_ms}"
            ),
            Self::RemoteTimeoutBeforeDispatch => {
                write!(formatter, "remote MCP request timed out before dispatch")
            }
            Self::RemoteCancelled => write!(
                formatter,
                "remote MCP request was cancelled before dispatch"
            ),
            Self::RemoteTransport => write!(formatter, "remote MCP transport did not complete"),
            Self::RemoteOutcomeUnknown { detail } => write!(
                formatter,
                "remote MCP call outcome is unknown; manual recovery is required ({detail})"
            ),
            Self::StdioTimeoutBeforeDispatch => {
                write!(formatter, "stdio MCP request timed out before dispatch")
            }
            Self::StdioOutcomeUnknown(error) => write!(
                formatter,
                "stdio MCP tool outcome is unknown. Use a new session to check the service without repeating the action ({error})"
            ),
            Self::PreviewOutcomeUnknown => write!(
                formatter,
                "preview MCP interaction outcome is unknown; manual recovery is required"
            ),
            Self::RemoteUnauthorized => {
                write!(formatter, "remote MCP authorization is required")
            }
            Self::RemoteUnauthorizedOutcomeUnknown => write!(
                formatter,
                "remote MCP call returned unauthorized after dispatch; outcome is unknown"
            ),
            Self::LegacySessionUnavailable => {
                write!(formatter, "legacy MCP session is unavailable")
            }
            Self::Protocol { code, message } => {
                write!(formatter, "MCP JSON-RPC error {code}: {message}")
            }
            Self::UnsupportedProtocolVersion => {
                write!(
                    formatter,
                    "MCP server did not negotiate the selected protocol"
                )
            }
            Self::UnsupportedResultType(kind) => {
                write!(formatter, "unsupported MCP result type {kind}")
            }
            Self::UnsupportedContent(kind) => {
                write!(formatter, "unsupported MCP tool content type {kind}")
            }
            Self::ToolResult(error) => write!(formatter, "invalid MCP tool result: {error}"),
        }
    }
}

impl Error for McpError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Process(error) => Some(error),
            Self::ToolResult(error) => Some(error),
            Self::StdioOutcomeUnknown(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<ProcessExecutionError> for McpError {
    fn from(error: ProcessExecutionError) -> Self {
        match error {
            ProcessExecutionError::SessionTerminated(termination) => {
                Self::ProcessTerminated(termination)
            }
            other => Self::Process(other),
        }
    }
}

impl From<InvalidToolResult> for McpError {
    fn from(error: InvalidToolResult) -> Self {
        Self::ToolResult(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_preview_counts(result: &ToolResult, source: &str, label: &str) {
        let preview = result.content().as_str();
        assert!(preview.len() <= MAX_TOOL_RESULT_BYTES);
        let marker = format!("\n[{label}: ");
        let (returned, fields) = preview
            .split_once(&marker)
            .expect("bounded preview has an explicit marker");
        let fields = fields
            .strip_suffix("]\n")
            .expect("bounded preview marker is complete");
        let mut counts = BTreeMap::new();
        for field in fields.split(", ") {
            let (name, value) = field.split_once('=').unwrap();
            counts.insert(name, value.parse::<usize>().unwrap());
        }
        let returned_bytes = counts["returned_bytes"];
        assert_eq!(counts["original_bytes"], source.len());
        assert_eq!(returned_bytes, returned.len());
        assert_eq!(counts["omitted_bytes"], source.len() - returned_bytes);
        assert!(source.is_char_boundary(returned_bytes));
        assert_eq!(returned, &source[..returned_bytes]);
    }

    fn preview_fixture_client(
        directory: &std::path::Path,
        cancellation: ProcessCancellation,
        script: &str,
    ) -> McpClient {
        use std::fs::{self, File};

        let workspace_root = directory.join("workspace");
        fs::create_dir(&workspace_root).unwrap();
        let workspace = Arc::new(
            ManagedWorkspace::open(
                &workspace_root,
                WorkspaceId::new("preview-outcome-workspace").unwrap(),
            )
            .unwrap(),
        );
        let runtime_path = directory.join("runtime");
        let artifacts_path = directory.join("artifacts");
        fs::create_dir(&runtime_path).unwrap();
        fs::create_dir(&artifacts_path).unwrap();
        let preview = ProcessPreviewCapability::stdio_mcp(
            4173,
            File::open(&runtime_path).unwrap(),
            File::open(&artifacts_path).unwrap(),
            runtime_path,
        )
        .unwrap();
        let argv = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            script.to_owned(),
            "preview-fixture".to_owned(),
            directory
                .join("request.json")
                .to_string_lossy()
                .into_owned(),
        ];
        let identity = McpServerIdentity::stdio_with_options(
            "preview-local",
            argv.clone(),
            McpProtocolVersion::V2026_07_28,
            Some(4173),
            McpServerTrust::Trusted,
        )
        .unwrap();
        let mut client = McpClient::new_with_preview(
            Arc::clone(&workspace),
            WorkspaceTrust::Trusted,
            identity,
            ProcessSandboxLevel::Guarded,
            Duration::from_secs(2),
            cancellation.clone(),
            ProcessFilesystemScope::None,
            Some(preview),
        )
        .unwrap();
        let process_intent = ProcessIntent {
            intent_digest: IntentDigest::new("preview-fixture-process").unwrap(),
            argv,
            cwd: None,
            environment: workspace.process_environment(),
            stdin: ProcessStdin::Null,
            capture_limit_bytes: 4096,
            timeout: Duration::from_secs(2),
            requested_network: ProcessNetworkPolicy::Denied,
            requested_filesystem: ProcessFilesystemScope::None,
        };
        client.process = Some(
            workspace
                .start_process_session(&process_intent, ProcessSandboxLevel::Guarded, &cancellation)
                .unwrap(),
        );
        client
    }

    fn preview_outcome_directory(label: &str) -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "codepursuit-preview-outcome-{}-{nanos:x}-{}-{label}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        directory
    }

    #[test]
    fn preview_call_cancelled_before_first_write_remains_known() {
        let directory = preview_outcome_directory("cancelled");
        let cancellation = ProcessCancellation::default();
        let mut client = preview_fixture_client(
            &directory,
            cancellation.clone(),
            "IFS= read -r line || exit 0; printf '%s\\n' \"$line\" >> \"$1\"; sleep 2",
        );
        cancellation.cancel();

        let result = client.call_tool(
            &IntentDigest::new("preview-call").unwrap(),
            "mutate",
            json!({}),
            ToolResultSensitivity::Workspace,
            &[],
        );

        assert!(
            matches!(
                result,
                Err(McpError::ProcessTerminated(ProcessTermination::Cancelled))
            ),
            "cancellation before any request byte is known: {result:?}"
        );
        assert!(!directory.join("request.json").exists());
        drop(client);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn stdio_tool_timeout_before_first_byte_is_a_known_failure() {
        let directory = preview_outcome_directory("stdio-timeout");
        let workspace =
            ManagedWorkspace::open(&directory, WorkspaceId::new("stdio-timeout").unwrap()).unwrap();
        let script = r#"read -r first
            echo '{"jsonrpc":"2.0","id":"codepursuit-1","error":{"code":-32602,"message":"invalid"}}'
            read -r second && echo unexpected > second.txt"#;
        let identity = McpServerIdentity::stdio(
            "stdio",
            vec!["/bin/sh".into(), "-c".into(), script.into()],
            McpServerTrust::Trusted,
        )
        .unwrap();
        let mut client = McpClient::new(
            Arc::new(workspace),
            WorkspaceTrust::Trusted,
            identity,
            ProcessSandboxLevel::Guarded,
            Duration::from_secs(2),
            ProcessCancellation::default(),
            ProcessFilesystemScope::None,
        )
        .unwrap();
        let call = |client: &mut McpClient| {
            client.call_tool(
                &IntentDigest::new("stdio-test").unwrap(),
                "create",
                json!({}),
                ToolResultSensitivity::Workspace,
                &[],
            )
        };
        assert!(matches!(
            call(&mut client),
            Err(McpError::Protocol { code: -32602, .. })
        ));
        client.set_timeout(Duration::ZERO);
        assert!(matches!(
            call(&mut client),
            Err(McpError::StdioTimeoutBeforeDispatch)
        ));
        drop(client);
        assert!(!directory.join("second.txt").exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn preview_call_response_loss_after_write_remains_unknown() {
        let directory = preview_outcome_directory("response-loss");
        let cancellation = ProcessCancellation::default();
        let mut client = preview_fixture_client(
            &directory,
            cancellation,
            "IFS= read -r line || exit 0; printf '%s\\n' \"$line\" >> \"$1\"",
        );

        let result = client.call_tool(
            &IntentDigest::new("preview-call").unwrap(),
            "mutate",
            json!({}),
            ToolResultSensitivity::Workspace,
            &[],
        );

        assert!(matches!(result, Err(McpError::PreviewOutcomeUnknown)));
        let request: Value =
            serde_json::from_str(&std::fs::read_to_string(directory.join("request.json")).unwrap())
                .unwrap();
        assert_eq!(request["method"], "tools/call");
        drop(client);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn legacy_tool_result_without_result_type_is_accepted() {
        let (outcome, result, selected) = parse_call_result(
            json!({
                "content": [{"type": "text", "text": "public result"}],
                "isError": false
            }),
            McpProtocolVersion::V2025_11_25,
            ToolResultSensitivity::Workspace,
        )
        .expect("ordinary 2025 tool result does not carry resultType");

        assert_eq!(outcome, EffectOutcome::Applied);
        assert_eq!(result.content().as_str(), "public result");
        assert!(selected.is_none());
        assert_eq!(
            result.injection_boundary(),
            ToolResultInjectionBoundary::UntrustedExternal
        );
        assert!(matches!(
            complete_result(json!({"tools": []}), McpProtocolVersion::V2026_07_28),
            Err(McpError::InvalidResponse("MCP resultType is missing"))
        ));
    }

    #[test]
    fn legacy_initialize_requires_the_pinned_version_and_server_identity() {
        let result = json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {"listChanged": true}},
            "serverInfo": {"name": "exa-search-server", "version": "3.2.1"},
            "instructions": "untrusted server guidance"
        });
        let initialized = parse_legacy_initialize_result(&result).unwrap();
        assert!(initialized.capabilities.contains_key("tools"));
        assert_eq!(initialized.server_info.name, "exa-search-server");
        assert_eq!(initialized.server_info.version, "3.2.1");
        assert_eq!(
            initialized.instructions.as_deref(),
            Some("untrusted server guidance")
        );

        let mut other_version = result;
        other_version["protocolVersion"] = json!("2025-06-18");
        assert!(matches!(
            parse_legacy_initialize_result(&other_version),
            Err(McpError::UnsupportedProtocolVersion)
        ));
    }

    #[test]
    fn legacy_session_ids_are_visible_ascii_bounded_and_single_valued() {
        use ureq::http::{HeaderMap, HeaderValue};

        let valid = HeaderValue::from_static("opaque-session-1");
        assert_eq!(
            McpSessionId::from_header(&valid).unwrap().expose(),
            "opaque-session-1"
        );
        assert!(matches!(
            McpSessionId::from_header(&HeaderValue::from_static("")),
            Err(McpError::InvalidSessionId)
        ));
        assert!(matches!(
            McpSessionId::from_header(&HeaderValue::from_bytes(b"\x80").unwrap()),
            Err(McpError::InvalidSessionId)
        ));
        let oversized = HeaderValue::from_bytes(&vec![b'x'; MCP_SESSION_ID_BYTES + 1]).unwrap();
        assert!(matches!(
            McpSessionId::from_header(&oversized),
            Err(McpError::InvalidSessionId)
        ));

        let mut headers = HeaderMap::new();
        headers.append("MCP-Session-Id", valid.clone());
        headers.append("MCP-Session-Id", valid);
        assert!(matches!(
            response_session_id(&headers),
            Err(McpError::InvalidSessionId)
        ));
    }

    #[test]
    fn remote_call_tcp_connect_rejection_is_known_before_dispatch() {
        use rustix::net::{
            AddressFamily, SocketFlags, SocketType, bind, getsockname, ipproto, socket_with,
        };
        use std::net::SocketAddr;

        let reserved = socket_with(
            AddressFamily::INET,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            Some(ipproto::TCP),
        )
        .unwrap();
        let address = SocketAddr::from(([127, 0, 0, 1], 0));
        bind(&reserved, &address).unwrap();
        let address = SocketAddr::try_from(getsockname(&reserved).unwrap()).unwrap();
        let port = address.port();

        let root = tempfile::tempdir().unwrap();
        let workspace = Arc::new(
            ManagedWorkspace::open(root.path(), WorkspaceId::new("mcp-connect-proof").unwrap())
                .unwrap(),
        );
        let expires_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 60_000;
        let identity = McpServerIdentity::streamable_http(
            "remote",
            &format!("https://127.0.0.1:{port}/mcp"),
            None,
            expires_at,
            McpProtocolVersion::V2026_07_28,
            McpServerTrust::Trusted,
        )
        .unwrap();
        let mut client = McpClient::new(
            workspace,
            WorkspaceTrust::Trusted,
            identity,
            ProcessSandboxLevel::Strong,
            Duration::from_secs(2),
            ProcessCancellation::default(),
            ProcessFilesystemScope::WorkspaceReadOnly,
        )
        .unwrap();
        let response = client.remote_request(
            "tools/call",
            "codepursuit-1",
            &json!({"params": {"name": "weather"}}),
            b"{}",
            &[],
        );
        drop(reserved);
        drop(client);
        root.close().unwrap();
        match response {
            Err(McpError::RemoteTransport) => {}
            Err(error) => panic!("expected a transport error before dispatch, got {error:?}"),
            Ok(_) => panic!("expected a transport error before dispatch, got a response"),
        }
    }

    #[test]
    fn remote_endpoint_rejects_explicit_invalid_ports_instead_of_using_default_https_port() {
        for endpoint in [
            "https://example.test:/mcp",
            "https://example.test:abc/mcp",
            "https://example.test:99999/mcp",
            "https://[::1]:99999/mcp",
        ] {
            assert!(
                matches!(
                    McpServerIdentity::canonical_http_endpoint(endpoint),
                    Err(McpError::InvalidConfiguration(_))
                ),
                "{endpoint}"
            );
        }
        assert_eq!(
            McpServerIdentity::canonical_http_endpoint("https://EXAMPLE.test:443/mcp").unwrap(),
            "https://example.test/mcp"
        );
    }

    #[test]
    fn oauth_unauthorized_is_distinguished_without_changing_static_server_mapping() {
        assert!(matches!(
            remote_unauthorized_error("tools/call"),
            McpError::RemoteUnauthorizedOutcomeUnknown
        ));
        assert!(matches!(
            remote_unauthorized_error("tools/list"),
            McpError::RemoteUnauthorized
        ));
        assert!(matches!(
            remote_response_error("tools/call"),
            McpError::RemoteOutcomeUnknown { .. }
        ));
    }

    #[test]
    fn remote_redaction_validates_envelope_first_and_covers_keys_and_protocol_errors() {
        let secret = McpSecret(b"codepursuit-1".to_vec());
        let session_id = McpSessionId::from_header(&ureq::http::HeaderValue::from_static(
            "private-session-value",
        ))
        .unwrap();
        let response = json!({
            "jsonrpc": "2.0",
            "id": "codepursuit-1",
            "result": {
                "resultType": "complete",
                "structuredContent": {
                    "codepursuit-1": "value",
                    "echo": "prefix-codepursuit-1-suffix",
                    "session": "echo private-session-value only internally"
                }
            }
        });
        let result =
            parse_remote_rpc_response(response, "codepursuit-1", Some(&secret), Some(&session_id))
                .unwrap()
                .expect("response id is validated before redaction");
        let encoded = serde_json::to_string(&result).unwrap();
        assert!(!encoded.contains("codepursuit-1"));
        assert!(!encoded.contains("private-session-value"));
        assert_eq!(result["structuredContent"]["[redacted]"], "value");
        assert_eq!(
            result["structuredContent"]["echo"],
            "prefix-[redacted]-suffix"
        );

        let rejection = json!({
            "jsonrpc": "2.0",
            "id": "codepursuit-1",
            "error": {
                "code": -32600,
                "message": "rejected: codepursuit-1 private-session-value"
            }
        });
        assert!(matches!(
            parse_remote_rpc_response(rejection, "codepursuit-1", Some(&secret), Some(&session_id)),
            Err(McpError::Protocol { message, .. })
                if message == "rejected: [redacted] [redacted]"
        ));

        let colliding_keys = json!({
            "jsonrpc": "2.0",
            "id": "codepursuit-1",
            "result": {
                "resultType": "complete",
                "structuredContent": {
                    "codepursuit-1": "secret-key",
                    "[redacted]": "existing-key"
                }
            }
        });
        assert!(matches!(
            parse_remote_rpc_response(
                colliding_keys,
                "codepursuit-1",
                Some(&secret),
                Some(&session_id),
            ),
            Err(McpError::InvalidResponse(
                "remote response could not be safely redacted"
            ))
        ));
    }

    #[test]
    fn complete_remote_selection_uses_verified_identity_and_redacted_body() {
        let secret = McpSecret(b"private-bearer-secret".to_vec());
        let session_id = McpSessionId::from_header(&ureq::http::HeaderValue::from_static(
            "private-session-value",
        ))
        .unwrap();
        let response = json!({
            "jsonrpc": "2.0",
            "id": "codepursuit-1",
            "result": {
                "resultType": "complete",
                "isError": true,
                "content": [{"type": "text", "text": "not the selected representation"}],
                "structuredContent": {
                    "message": format!("{} private-bearer-secret private-session-value tail", "x".repeat(70_000))
                }
            }
        });
        assert!(matches!(
            parse_remote_rpc_response(
                response.clone(),
                "wrong-id",
                Some(&secret),
                Some(&session_id),
            ),
            Err(McpError::InvalidResponse("JSON-RPC response id changed"))
        ));
        let terminal =
            parse_remote_rpc_response(response, "codepursuit-1", Some(&secret), Some(&session_id))
                .unwrap()
                .unwrap();
        let (outcome, preview, selected) = parse_call_result(
            terminal,
            McpProtocolVersion::V2026_07_28,
            ToolResultSensitivity::Sensitive,
        )
        .unwrap();
        assert_eq!(outcome, EffectOutcome::Failed);
        let selected = selected.unwrap();
        assert_eq!(
            selected.representation,
            McpResultRepresentation::StructuredJson
        );
        let decoded: Value = serde_json::from_str(&selected.text).unwrap();
        let text = decoded["message"].as_str().unwrap();
        assert!(text.ends_with("[redacted] [redacted] tail"));
        for secret in ["private-bearer-secret", "private-session-value"] {
            assert!(!selected.text.contains(secret));
            assert!(!preview.content().as_str().contains(secret));
        }
        let debug = format!("{selected:?}");
        assert!(debug.contains("text_bytes"));
        assert!(!debug.contains("tail"));

        let invalid = json!({
            "resultType": "partial",
            "content": [{"type": "text", "text": "x".repeat(70_000)}]
        });
        let error = parse_call_result(
            invalid,
            McpProtocolVersion::V2026_07_28,
            ToolResultSensitivity::Workspace,
        )
        .expect_err("partial responses cannot produce selected text");
        assert!(matches!(
            remote_tool_result_error(error),
            McpError::RemoteOutcomeUnknown { .. }
        ));
    }

    #[test]
    fn sse_catalog_notification_preserves_the_terminal_result() {
        let stream = concat!(
            r#"data: {"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#,
            "\n\n",
            r#"data: {"jsonrpc":"2.0","id":"one","result":{"resultType":"complete"}}"#,
            "\n\n"
        );
        let mut catalog = catalog::Catalog::default();
        let result = read_sse_terminal(stream.as_bytes(), "one", None, None, &mut catalog)
            .unwrap()
            .unwrap();
        assert!(catalog.tools_changed);
        assert_eq!(result["resultType"], "complete");
        for method in [
            "resources/list",
            "resources/read",
            "prompts/list",
            "prompts/get",
        ] {
            assert!(matches!(
                remote_response_error(method),
                McpError::RemoteOutcomeUnknown { .. }
            ));
            assert!(matches!(
                remote_unauthorized_error(method),
                McpError::RemoteUnauthorizedOutcomeUnknown
            ));
        }
    }

    #[test]
    fn sse_terminal_accepts_mixed_line_endings_and_one_leading_bom() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": "codepursuit-1",
            "result": {"resultType": "complete", "content": []}
        });
        let response = serde_json::to_string(&response).unwrap();
        let event = format!("\u{feff}: comment\r\nevent: message\ndata: {response}\r\r\n");
        let parsed = read_sse_terminal(
            event.as_bytes(),
            "codepursuit-1",
            None,
            None,
            &mut catalog::Catalog::default(),
        )
        .unwrap()
        .expect("matching SSE response is terminal");
        assert_eq!(parsed["resultType"], "complete");

        let truncated = format!("\u{feff}data: {response}\r\n");
        let error = read_sse_terminal(
            truncated.as_bytes(),
            "codepursuit-1",
            None,
            None,
            &mut catalog::Catalog::default(),
        )
        .expect_err("an SSE response without a terminating event is unknown");
        assert!(
            error.to_string().contains(MCP_UNKNOWN_REASON_INCOMPLETE),
            "{error}"
        );

        let malformed = concat!(
            "data: {\"jsonrpc\":\"2.0\",\"id\":\"request-id-bait\",",
            "\"result\":{\"credential\":\"credential-bait\",",
            "\"session\":\"session-bait\"},}\n\n"
        );
        let error = read_sse_terminal(
            malformed.as_bytes(),
            "expected-request-id",
            None,
            None,
            &mut catalog::Catalog::default(),
        )
        .expect_err("malformed SSE JSON is unknown");
        let display = error.to_string();
        assert!(
            display.contains("response format or request identity could not be validated"),
            "{display}"
        );
        assert!(!display.contains("request-id-bait"), "{display}");
        assert!(!display.contains("credential-bait"), "{display}");
        assert!(!display.contains("session-bait"), "{display}");
    }

    #[test]
    fn non_success_http_status_cannot_be_settled_by_a_result_error_field() {
        let response = json!({
            "jsonrpc": "2.0",
            "id": "request-1",
            "result": {
                "resultType": "complete",
                "content": [],
                "error": "application result data"
            }
        });
        let result = parse_rpc_response(response, "request-1")
            .unwrap()
            .expect("matching JSON-RPC result is terminal");
        assert!(matches!(
            verify_remote_response_status("tools/call", 500),
            Err(McpError::RemoteOutcomeUnknown { .. })
        ));

        let rejection = json!({
            "jsonrpc": "2.0",
            "id": "request-1",
            "error": {"code": -32600, "message": "rejected"}
        });
        assert!(matches!(
            parse_rpc_response(rejection, "request-1"),
            Err(McpError::Protocol { code: -32600, .. })
        ));
        assert!(result.get("error").is_some());
    }

    #[test]
    fn responses_cannot_mix_terminal_results_or_change_request_identity() {
        let both = json!({"jsonrpc": "2.0", "id": "codepursuit-2", "result": {}, "error": {"code": -32603, "message": "failed"}});
        assert!(matches!(
            parse_rpc_response(both, "codepursuit-2"),
            Err(McpError::InvalidResponse(_))
        ));
        let stale = json!({"jsonrpc": "2.0", "id": "codepursuit-1", "result": {}});
        assert!(matches!(
            parse_rpc_response(stale, "codepursuit-2"),
            Err(McpError::InvalidResponse(_))
        ));
    }

    #[test]
    fn remote_header_mappings_follow_static_paths_and_encode_unsafe_values() {
        let schema = json!({
            "type": "object",
            "properties": {
                "tenant": {"type": "object", "properties": {
                    "id": {"type": "string", "x-mcp-header": "Tenant"}
                }},
                "active": {"type": "boolean", "x-mcp-header": "Active"},
                "sequence": {"type": "integer", "x-mcp-header": "Sequence"},
                "optional": {"type": "string", "x-mcp-header": "Optional"}
            }
        });
        let mappings = compile_header_bindings(&schema).unwrap();
        assert_eq!(mappings.len(), 4);
        let headers = values_for_headers(
            &json!({
                "tenant": {"id": "a\r\nb"},
                "active": false,
                "sequence": 9007199254740991i64,
                "optional": null
            }),
            &mappings,
        )
        .unwrap();
        assert_eq!(headers.len(), 3);
        let tenant = headers
            .iter()
            .find(|(name, _)| name == "Mcp-Param-Tenant")
            .unwrap();
        assert_eq!(tenant.1, format!("=?base64?{}?=", BASE64.encode(b"a\r\nb")));
        assert_eq!(
            encode_header_text("=?base64?payload?="),
            format!("=?base64?{}?=", BASE64.encode(b"=?base64?payload?="))
        );
        assert_eq!(
            encode_header_text(" tenant-a "),
            format!("=?base64?{}?=", BASE64.encode(b" tenant-a "))
        );
        assert_eq!(
            headers
                .iter()
                .find(|(name, _)| name == "Mcp-Param-Active")
                .unwrap()
                .1,
            "false"
        );
        assert_eq!(
            headers
                .iter()
                .find(|(name, _)| name == "Mcp-Param-Sequence")
                .unwrap()
                .1,
            "9007199254740991"
        );
    }

    #[test]
    fn unsupported_header_schema_shapes_are_rejected_without_affecting_peer_tools() {
        for schema in [
            json!({"type":"object","properties":{"token":{"type":"number","x-mcp-header":"Token"}}}),
            json!({"type":"object","properties":{"token":{"type":"string","x-mcp-header":"Bad Name"}}}),
            json!({"type":"object","properties":{"token":{"type":"string","x-mcp-header":"Tenant"},"other":{"type":"string","x-mcp-header":"tenant"}}}),
            json!({"type":"object","properties":{"tokens":{"type":"array","items":{"type":"string","x-mcp-header":"Token"}}}}),
        ] {
            assert!(matches!(
                compile_header_bindings(&schema),
                Err(McpError::InvalidHeaderAnnotation)
            ));
        }
        let valid = json!({"name":"valid","inputSchema":{"type":"object","properties":{"city":{"type":"string"}}}});
        let invalid = json!({"name":"invalid","inputSchema":{"type":"object","properties":{"token":{"type":"number","x-mcp-header":"Token"}}}});
        assert!(parse_tool(&valid, true).is_ok());
        assert!(matches!(
            parse_tool(&invalid, true),
            Err(McpError::InvalidHeaderAnnotation)
        ));
    }

    #[test]
    fn header_mapping_fingerprint_is_part_of_the_approved_intent() {
        let first = McpToolBinding::new_with_headers(
            "remote",
            "lookup",
            vec!["mcp:remote:lookup".into()],
            vec!["https://example.test/mcp".into()],
            EffectRecovery::ManualRecovery,
            ToolResultSensitivity::Workspace,
            vec![McpHeaderBinding {
                property_path: vec!["tenant".into()],
                suffix: "Tenant".into(),
            }],
        )
        .unwrap();
        let same = McpToolBinding::new_with_headers(
            "remote",
            "lookup",
            vec!["mcp:remote:lookup".into()],
            vec!["https://example.test/mcp".into()],
            EffectRecovery::ManualRecovery,
            ToolResultSensitivity::Workspace,
            vec![McpHeaderBinding {
                property_path: vec!["tenant".into()],
                suffix: "Tenant".into(),
            }],
        )
        .unwrap();
        let changed = McpToolBinding::new_with_headers(
            "remote",
            "lookup",
            vec!["mcp:remote:lookup".into()],
            vec!["https://example.test/mcp".into()],
            EffectRecovery::ManualRecovery,
            ToolResultSensitivity::Workspace,
            vec![McpHeaderBinding {
                property_path: vec!["account".into()],
                suffix: "Tenant".into(),
            }],
        )
        .unwrap();
        let workspace = WorkspaceId::new("workspace").unwrap();
        let tool_call = ToolCallId::new("call").unwrap();
        let effect = EffectId::new("effect").unwrap();
        let first_intent = first
            .intent(
                workspace.clone(),
                tool_call.clone(),
                effect.clone(),
                json!({"tenant":"private-tenant-value"}),
            )
            .unwrap();
        let same_intent = same
            .intent(
                workspace.clone(),
                tool_call.clone(),
                effect.clone(),
                json!({"tenant":"private-tenant-value"}),
            )
            .unwrap();
        let changed_intent = changed
            .intent(
                workspace,
                tool_call,
                effect,
                json!({"tenant":"private-tenant-value"}),
            )
            .unwrap();
        assert_eq!(first_intent, same_intent);
        assert_ne!(first_intent, changed_intent);
        assert_eq!(
            first_intent.egress_destinations(),
            ["https://example.test/mcp"]
        );
        assert_eq!(
            first_intent.effect().recovery(),
            &EffectRecovery::ManualRecovery
        );
        let source = first.result_source(McpResultRepresentation::StructuredJson);
        assert_eq!(source.server_id, "remote");
        assert_eq!(source.tool_name, "lookup");
        assert_eq!(source.resources.as_slice(), first_intent.resources());
        assert_eq!(
            source.egress_destinations.as_slice(),
            first_intent.egress_destinations()
        );
        assert!(
            source
                .resources
                .iter()
                .any(|resource| resource.starts_with("mcp-header-map-sha256:"))
        );
        assert!(
            !serde_json::to_string(&source)
                .unwrap()
                .contains("private-tenant-value")
        );
    }

    #[test]
    fn oversized_remote_text_result_returns_a_bounded_incomplete_preview() {
        // This matches the fresh public diagnostic shape: one complete legacy MCP response
        // with a 77,414-byte text result, below the HTTP/SSE cap but above ToolResult's cap.
        let source = "x".repeat(77_414);
        let response = json!({"content": [{"type": "text", "text": source.clone()}]});
        let (outcome, result, selected) = parse_call_result(
            response,
            McpProtocolVersion::V2025_11_25,
            ToolResultSensitivity::Workspace,
        )
        .unwrap();

        assert_eq!(outcome, EffectOutcome::Applied);
        assert!(matches!(
            result.content(),
            codepursuit_protocol::ToolResultContent::Text(_)
        ));
        assert_eq!(result.sensitivity(), ToolResultSensitivity::Workspace);
        assert_eq!(
            result.injection_boundary(),
            ToolResultInjectionBoundary::UntrustedExternal
        );
        assert_preview_counts(&result, &source, "MCP text result preview incomplete");
        let selected = selected.unwrap();
        assert_eq!(selected.text, source);
        assert_eq!(selected.representation, McpResultRepresentation::Utf8Text);
    }

    #[test]
    fn http_sse_cap_allows_large_complete_search_and_rejects_over_cap_streams() {
        let source = "x".repeat(147_938);
        let response = json!({
            "jsonrpc": "2.0",
            "id": "codepursuit-2",
            "result": {"content": [{"type": "text", "text": source.clone()}]}
        });
        let event = format!(
            "event: message\ndata: {}\n\n",
            serde_json::to_string(&response).unwrap()
        );
        assert!(event.len() > MCP_STDIO_CAPTURE_BYTES);
        assert!(event.len() < 1024 * 1024);
        let terminal = read_sse_terminal(
            event.as_bytes(),
            "codepursuit-2",
            None,
            None,
            &mut catalog::Catalog::default(),
        )
        .unwrap()
        .expect("matching terminal response is complete");
        let (outcome, result, selected) = parse_call_result(
            terminal,
            McpProtocolVersion::V2025_11_25,
            ToolResultSensitivity::Workspace,
        )
        .unwrap();

        assert_eq!(outcome, EffectOutcome::Applied);
        assert_preview_counts(&result, &source, "MCP text result preview incomplete");
        assert_eq!(selected.unwrap().text, source);

        let over_cap_comment = format!(": {}\n", "x".repeat(MCP_HTTP_RESPONSE_BYTES + 1));
        let over_cap = format!("{over_cap_comment}{event}");
        let error = read_sse_terminal(
            over_cap.as_bytes(),
            "codepursuit-2",
            None,
            None,
            &mut catalog::Catalog::default(),
        )
        .expect_err("over-limit SSE response is unknown");
        assert!(matches!(
            &error,
            McpError::RemoteOutcomeUnknown { detail }
                if *detail == MCP_UNKNOWN_REASON_RECEIVE_LIMIT
        ));
        assert!(
            error
                .to_string()
                .contains("response exceeded the local 1 MiB receive limit"),
            "{error}"
        );
    }

    #[test]
    fn oversized_mcp_text_preview_preserves_utf8_and_reported_error() {
        let first = "界".repeat(MAX_TOOL_RESULT_BYTES / "界".len() + 100);
        let source = format!("{first}\n尾");
        let response = json!({
            "isError": true,
            "content": [
                {"type": "text", "text": first},
                {"type": "text", "text": "尾"}
            ]
        });
        let (outcome, result, selected) = parse_call_result(
            response,
            McpProtocolVersion::V2025_11_25,
            ToolResultSensitivity::Public,
        )
        .unwrap();

        assert_eq!(outcome, EffectOutcome::Failed);
        assert_preview_counts(&result, &source, "MCP text result preview incomplete");
        let selected = selected.unwrap();
        assert_eq!(selected.text, source);
        assert_eq!(selected.representation, McpResultRepresentation::Utf8Text);
    }

    #[test]
    fn text_at_inline_limit_has_no_complete_result() {
        let source = "x".repeat(MAX_TOOL_RESULT_BYTES);
        let (outcome, result, selected) = parse_call_result(
            json!({"content": [{"type": "text", "text": source.clone()}]}),
            McpProtocolVersion::V2025_11_25,
            ToolResultSensitivity::Workspace,
        )
        .unwrap();
        assert_eq!(outcome, EffectOutcome::Applied);
        assert_eq!(result.content().as_str(), source);
        assert!(selected.is_none());
    }

    #[test]
    fn oversized_structured_content_becomes_an_explicit_text_json_preview() {
        let structured = json!({"text": "x".repeat(MAX_TOOL_RESULT_BYTES + 100)});
        let source = serde_json::to_string(&structured).unwrap();
        let response = json!({"structuredContent": structured});
        let (outcome, result, selected) = parse_call_result(
            response,
            McpProtocolVersion::V2025_11_25,
            ToolResultSensitivity::Sensitive,
        )
        .unwrap();

        assert_eq!(outcome, EffectOutcome::Applied);
        assert!(matches!(
            result.content(),
            codepursuit_protocol::ToolResultContent::Text(_)
        ));
        assert_eq!(result.sensitivity(), ToolResultSensitivity::Sensitive);
        assert_eq!(
            result.injection_boundary(),
            ToolResultInjectionBoundary::UntrustedExternal
        );
        assert_preview_counts(
            &result,
            &source,
            "MCP structuredContent JSON text preview incomplete (not complete JSON)",
        );
        let selected = selected.unwrap();
        assert_eq!(selected.text, source);
        assert_eq!(
            selected.representation,
            McpResultRepresentation::StructuredJson
        );

        let small = json!({"structuredContent": {"ok": true}});
        let (_, small_result, small_selected) = parse_call_result(
            small,
            McpProtocolVersion::V2025_11_25,
            ToolResultSensitivity::Public,
        )
        .unwrap();
        assert!(matches!(
            small_result.content(),
            codepursuit_protocol::ToolResultContent::Json(value) if value == "{\"ok\":true}"
        ));
        assert!(small_selected.is_none());
    }

    #[test]
    fn tool_results_still_reject_unsupported_content() {
        let content_kind = "private-content-kind-bait";
        let image = json!({
            "resultType": "complete",
            "content": [{
                "type": content_kind,
                "data": "credential-bait",
                "mimeType": "session-bait",
                "text": "request-id-bait"
            }]
        });
        let error = parse_call_result(
            image,
            McpProtocolVersion::V2026_07_28,
            ToolResultSensitivity::Workspace,
        )
        .expect_err("unsupported content remains unaccepted");
        assert!(matches!(
            &error,
            McpError::UnsupportedContent(kind) if kind == content_kind
        ));

        let error = remote_tool_result_error(error);
        assert!(matches!(
            &error,
            McpError::RemoteOutcomeUnknown { detail }
                if *detail == MCP_UNKNOWN_REASON_UNSUPPORTED_TOOL_RESULT
        ));
        let display = error.to_string();
        assert!(!display.contains(content_kind), "{display}");
        assert!(!display.contains("credential-bait"), "{display}");
        assert!(!display.contains("session-bait"), "{display}");
        assert!(!display.contains("request-id-bait"), "{display}");
    }
}
