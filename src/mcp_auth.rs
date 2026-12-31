use crate::product::{McpServerConfig, ProductConfig};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use codepursuit_extensions::{
    MCP_CLIENT_NAME, MCP_CLIENT_VERSION, MCP_PROTOCOL_VERSION, McpBearerCredential,
    McpProtocolVersion, McpServerIdentity,
};
use codepursuit_platform::{AbortableTcpConnector, ProcessCancellation, PublicAddressResolver};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use ureq::Agent;
use ureq::http::{HeaderMap, Method, Uri};
use ureq::unversioned::resolver::{DefaultResolver, Resolver};
use ureq::unversioned::transport::{Connector, RustlsConnector};

const STORE_VERSION: u16 = 1;
const MAX_STORE_BYTES: usize = 1024 * 1024;
const MAX_OAUTH_RESPONSE_BYTES: usize = 128 * 1024;
const MAX_OAUTH_REQUEST_BYTES: usize = 128 * 1024;
const MAX_OAUTH_HEADER_BYTES: usize = 24 * 1024;
const MAX_CALLBACK_BYTES: usize = 8 * 1024;
const OAUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const OAUTH_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const LOCK_WAIT: Duration = Duration::from_secs(35);
const LOCK_POLL: Duration = Duration::from_millis(25);
const TOKEN_REFRESH_SKEW_MS: u64 = 30_000;
const MAX_TOKEN_LIFETIME_SECONDS: u64 = 366 * 24 * 60 * 60;
const MAX_ACCESS_TOKEN_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpAuthCommand {
    Login,
    Logout,
    Status,
}

#[derive(Debug)]
pub(crate) enum McpOAuthError {
    InvalidServer,
    StaticCredentialConfigured,
    EgressExpired,
    Cancelled,
    TimedOut,
    StorePathUnavailable,
    StoreInsideWorkspace,
    StorePermissions,
    StoreCorrupt,
    StoreTooLarge,
    OAuthRequestTooLarge,
    StoreBusy,
    GrantChanged,
    ReauthenticationRequired,
    RefreshUncertain,
    OAuthDiscoveryFailed,
    OAuthMetadataInvalid,
    OAuthRegistrationFailed,
    OAuthCallbackInvalid,
    OAuthAuthorizationFailed,
    OAuthTokenInvalid,
    Io,
}

impl fmt::Display for McpOAuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidServer => "MCP server is not a configured remote HTTP server",
            Self::StaticCredentialConfigured => {
                "MCP server uses credential_env; OAuth login/logout cannot change its static Bearer credential; remove that configuration to stop sending it"
            }
            Self::EgressExpired => "MCP server egress authorization has expired",
            Self::Cancelled => "OAuth operation was cancelled",
            Self::TimedOut => "OAuth operation exceeded its time limit",
            Self::StorePathUnavailable => "the private MCP auth store path is unavailable",
            Self::StoreInsideWorkspace => {
                "the MCP auth store resolves inside the active Workspace and was refused"
            }
            Self::StorePermissions => {
                "the MCP auth store must be a private regular file in a private directory"
            }
            Self::StoreCorrupt => "the MCP auth store is invalid; no credential was used",
            Self::StoreTooLarge => "the MCP auth store or OAuth response exceeded its size limit",
            Self::OAuthRequestTooLarge => "an OAuth request exceeded its size limit",
            Self::StoreBusy => "the MCP auth store is busy in another process",
            Self::GrantChanged => {
                "MCP authorization changed after this Session opened; reopen the Session"
            }
            Self::ReauthenticationRequired => {
                "MCP authorization needs login; run `codepursuit mcp login --config <config> <server-id>` and reopen the Session"
            }
            Self::RefreshUncertain => {
                "refresh outcome is uncertain; the old refresh token was not reused; run `codepursuit mcp login --config <config> <server-id>` and reopen the Session"
            }
            Self::OAuthDiscoveryFailed => "MCP OAuth discovery failed",
            Self::OAuthMetadataInvalid => "MCP OAuth metadata failed validation",
            Self::OAuthRegistrationFailed => "MCP OAuth public-client registration failed",
            Self::OAuthCallbackInvalid => "MCP OAuth callback was invalid; no code was exchanged",
            Self::OAuthAuthorizationFailed => "MCP OAuth authorization was not completed",
            Self::OAuthTokenInvalid => "MCP OAuth token response failed validation",
            Self::Io => "MCP OAuth local I/O failed",
        };
        formatter.write_str(message)
    }
}

impl Error for McpOAuthError {}

impl From<io::Error> for McpOAuthError {
    fn from(_: io::Error) -> Self {
        Self::Io
    }
}

#[derive(Clone)]
pub(crate) struct McpOAuthStore {
    directory: PathBuf,
    path: PathBuf,
    workspace_root: PathBuf,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoreDocument {
    version: u16,
    grants: Vec<StoredGrant>,
}

impl Default for StoreDocument {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            grants: Vec::new(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredGrant {
    server_id: String,
    endpoint: String,
    resource: String,
    issuer: String,
    token_endpoint: String,
    client_id: String,
    redirect_uri: String,
    grant_id: String,
    access_token: SecretBytes,
    refresh_token: Option<SecretBytes>,
    expires_at_unix_ms: Option<u64>,
    state: GrantState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GrantState {
    Active,
    RefreshUncertain,
    ReauthRequired,
}

struct SecretBytes(Vec<u8>);

impl SecretBytes {
    fn new(value: String) -> Self {
        Self(value.into_bytes())
    }

    fn duplicate(&self) -> Self {
        Self(self.0.clone())
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("validated OAuth tokens are ASCII")
    }

    fn into_string(mut self) -> String {
        String::from_utf8(std::mem::take(&mut self.0)).expect("validated OAuth tokens are ASCII")
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

struct SecretBuffer(Vec<u8>);

impl Drop for SecretBuffer {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

impl Serialize for SecretBytes {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SecretBytes {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        if !valid_token(&value) {
            return Err(serde::de::Error::custom("invalid token"));
        }
        Ok(Self::new(value))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoredGrantStatus {
    Active,
    RefreshUncertain,
    ReauthRequired,
}

pub(crate) struct SessionGrant {
    pub(crate) grant_id: String,
    pub(crate) status: StoredGrantStatus,
}

pub(crate) struct OAuthDispatchLease {
    lock: Option<LockedStore>,
    credential: Option<McpBearerCredential>,
    grant_id: Option<String>,
}

impl OAuthDispatchLease {
    pub(crate) fn take_credential(&mut self) -> Option<McpBearerCredential> {
        self.credential.take()
    }

    pub(crate) fn mark_reauthentication_required(&mut self) -> Result<(), McpOAuthError> {
        let Some(lock) = self.lock.as_mut() else {
            return Ok(());
        };
        let Some(grant_id) = self.grant_id.as_deref() else {
            return Ok(());
        };
        if let Some(grant) = lock
            .document
            .grants
            .iter_mut()
            .find(|grant| grant.grant_id == grant_id)
        {
            grant.state = GrantState::ReauthRequired;
            lock.persist()?;
        }
        Ok(())
    }
}

struct LockedStore {
    store: McpOAuthStore,
    _lock_file: File,
    document: StoreDocument,
}

impl LockedStore {
    fn persist(&mut self) -> Result<(), McpOAuthError> {
        self.store.write_document(&self.document)
    }
}

impl McpOAuthStore {
    pub(crate) fn for_workspace(workspace_root: &Path) -> Result<Self, McpOAuthError> {
        let state_root = if let Some(value) = std::env::var_os("XDG_STATE_HOME") {
            let path = PathBuf::from(value);
            if !path.is_absolute() {
                return Err(McpOAuthError::StorePathUnavailable);
            }
            path
        } else {
            let home = std::env::var_os("HOME").ok_or(McpOAuthError::StorePathUnavailable)?;
            let home = PathBuf::from(home);
            if !home.is_absolute() {
                return Err(McpOAuthError::StorePathUnavailable);
            }
            home.join(".local").join("state")
        };
        Self::at_directory(&state_root.join("codepursuit"), workspace_root)
    }

    fn at_directory(directory: &Path, workspace_root: &Path) -> Result<Self, McpOAuthError> {
        let workspace_root =
            fs::canonicalize(workspace_root).map_err(|_| McpOAuthError::StorePathUnavailable)?;
        let directory = resolve_without_creating(directory)?;
        if directory.starts_with(&workspace_root) {
            return Err(McpOAuthError::StoreInsideWorkspace);
        }
        let path = directory.join("mcp-auth.json");
        if let Ok(metadata) = fs::symlink_metadata(&path) {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(McpOAuthError::StorePermissions);
            }
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(McpOAuthError::StorePermissions);
            }
            let canonical =
                fs::canonicalize(&path).map_err(|_| McpOAuthError::StorePathUnavailable)?;
            if canonical.starts_with(&workspace_root) {
                return Err(McpOAuthError::StoreInsideWorkspace);
            }
        }
        let store = Self {
            directory,
            path,
            workspace_root,
        };
        if store.directory.exists() {
            store.validate_private_directory()?;
        }
        Ok(store)
    }

    pub(crate) fn lookup(
        &self,
        server_id: &str,
        endpoint: &str,
    ) -> Result<Option<SessionGrant>, McpOAuthError> {
        let Some(document) = self.read_document()? else {
            return Ok(None);
        };
        if let Some(grant) = document
            .grants
            .iter()
            .find(|grant| grant.server_id == server_id && grant.endpoint == endpoint)
        {
            return Ok(Some(SessionGrant {
                grant_id: grant.grant_id.clone(),
                status: status(grant.state),
            }));
        }
        if document
            .grants
            .iter()
            .any(|grant| grant.server_id == server_id)
        {
            return Err(McpOAuthError::GrantChanged);
        }
        Ok(None)
    }

    pub(crate) fn begin_dispatch(
        &self,
        server_id: &str,
        endpoint: &str,
        expected_grant_id: Option<&str>,
        egress_expires_at_unix_ms: u64,
        cancellation: &ProcessCancellation,
        deadline: Instant,
    ) -> Result<OAuthDispatchLease, McpOAuthError> {
        if cancellation.is_cancelled() {
            return Err(McpOAuthError::Cancelled);
        }
        if now_millis().is_none_or(|now| now >= egress_expires_at_unix_ms) {
            return Err(McpOAuthError::EgressExpired);
        }
        if expected_grant_id.is_none() {
            let Some(document) = self.read_document()? else {
                return Ok(OAuthDispatchLease {
                    lock: None,
                    credential: None,
                    grant_id: None,
                });
            };
            if document
                .grants
                .iter()
                .any(|grant| grant.server_id == server_id)
            {
                return Err(McpOAuthError::GrantChanged);
            }
            return Ok(OAuthDispatchLease {
                lock: None,
                credential: None,
                grant_id: None,
            });
        }
        let mut lock = self.acquire_lock(false, cancellation, deadline)?;
        let Some(grant_index) = lock
            .document
            .grants
            .iter()
            .position(|grant| grant.server_id == server_id && grant.endpoint == endpoint)
        else {
            return Err(McpOAuthError::GrantChanged);
        };
        let current_grant_id = lock.document.grants[grant_index].grant_id.clone();
        if expected_grant_id != Some(current_grant_id.as_str()) {
            return Err(McpOAuthError::GrantChanged);
        }
        let grant_state = lock.document.grants[grant_index].state;
        if grant_state == GrantState::RefreshUncertain {
            return Err(McpOAuthError::RefreshUncertain);
        }
        if grant_state == GrantState::ReauthRequired {
            return Err(McpOAuthError::ReauthenticationRequired);
        }
        if lock.document.grants[grant_index]
            .expires_at_unix_ms
            .is_some_and(|expiry| {
                now_millis().is_none_or(|now| expiry <= now.saturating_add(TOKEN_REFRESH_SKEW_MS))
            })
        {
            let refresh_values = {
                let grant = &lock.document.grants[grant_index];
                grant.refresh_token.as_ref().map(|refresh_token| {
                    (
                        grant.token_endpoint.clone(),
                        grant.resource.clone(),
                        grant.client_id.clone(),
                        refresh_token.duplicate(),
                        grant.grant_id.clone(),
                    )
                })
            };
            let Some((token_endpoint, resource, client_id, refresh_token, grant_id)) =
                refresh_values
            else {
                lock.document.grants[grant_index].state = GrantState::ReauthRequired;
                lock.persist()?;
                return Err(McpOAuthError::ReauthenticationRequired);
            };
            if cancellation.is_cancelled() {
                return Err(McpOAuthError::Cancelled);
            }
            if now_millis().is_none_or(|now| now >= egress_expires_at_unix_ms) {
                return Err(McpOAuthError::EgressExpired);
            }
            lock.document.grants[grant_index].state = GrantState::RefreshUncertain;
            lock.persist()?;
            let replacement = match refresh_grant(
                &token_endpoint,
                &resource,
                &client_id,
                refresh_token.as_str(),
                egress_expires_at_unix_ms,
                cancellation,
                deadline,
            ) {
                Ok(replacement) => replacement,
                Err(_) => return Err(McpOAuthError::RefreshUncertain),
            };
            persist_rotated_refresh(
                &mut lock,
                grant_index,
                &grant_id,
                refresh_token.as_str(),
                replacement,
            )?;
        }
        let grant = &lock.document.grants[grant_index];
        let credential = McpBearerCredential::new(
            grant.access_token.duplicate().into_string(),
            grant.grant_id.clone(),
        )
        .map_err(|_| McpOAuthError::StoreCorrupt)?;
        Ok(OAuthDispatchLease {
            lock: Some(lock),
            credential: Some(credential),
            grant_id: Some(current_grant_id),
        })
    }

    fn put_grant(
        &self,
        grant: StoredGrant,
        cancellation: &ProcessCancellation,
    ) -> Result<(), McpOAuthError> {
        let mut lock = self.acquire_lock(true, cancellation, Instant::now() + LOCK_WAIT)?;
        lock.document
            .grants
            .retain(|current| current.server_id != grant.server_id);
        lock.document.grants.push(grant);
        if cancellation.is_cancelled() {
            return Err(McpOAuthError::Cancelled);
        }
        lock.persist()
    }

    fn remove_server(
        &self,
        server_id: &str,
        cancellation: &ProcessCancellation,
    ) -> Result<(), McpOAuthError> {
        if !self.path.exists() && !self.lock_path().exists() {
            return Ok(());
        }
        let mut lock = self.acquire_lock(false, cancellation, Instant::now() + LOCK_WAIT)?;
        lock.document
            .grants
            .retain(|grant| grant.server_id != server_id);
        if cancellation.is_cancelled() {
            return Err(McpOAuthError::Cancelled);
        }
        lock.persist()
    }

    pub(crate) fn status_lines(
        &self,
        server_id: Option<&str>,
        servers: &[McpServerConfig],
    ) -> Result<Vec<String>, McpOAuthError> {
        let Some(document) = self.read_document()? else {
            return Ok(servers
                .iter()
                .filter(|server| server_id.is_none_or(|id| server.id == id))
                .filter(|server| server.transport.as_deref() == Some("streamable_http"))
                .map(|server| {
                    let status = if server.credential_env.is_some() {
                        "static Bearer credential configured"
                    } else {
                        "not authenticated"
                    };
                    format!("{}: {status}", safe_display(&server.id))
                })
                .collect());
        };
        let mut lines = Vec::new();
        for server in servers
            .iter()
            .filter(|server| server_id.is_none_or(|id| server.id == id))
            .filter(|server| server.transport.as_deref() == Some("streamable_http"))
        {
            if server.credential_env.is_some() {
                lines.push(format!(
                    "{}: static Bearer credential configured",
                    safe_display(&server.id)
                ));
                continue;
            }
            let endpoint = server
                .url
                .as_deref()
                .and_then(|url| McpServerIdentity::canonical_http_endpoint(url).ok())
                .unwrap_or_default();
            match document
                .grants
                .iter()
                .find(|grant| grant.server_id == server.id && grant.endpoint == endpoint)
            {
                Some(grant) => {
                    let status = match grant.state {
                        GrantState::Active
                            if grant.expires_at_unix_ms.is_some_and(|expiry| {
                                now_millis().is_some_and(|now| expiry <= now)
                            }) =>
                        {
                            "expired"
                        }
                        GrantState::Active => "authenticated",
                        GrantState::RefreshUncertain => "reauth required (refresh uncertain)",
                        GrantState::ReauthRequired => "reauth required",
                    };
                    lines.push(format!("{}: {status}", safe_display(&server.id)));
                }
                None if document
                    .grants
                    .iter()
                    .any(|grant| grant.server_id == server.id) =>
                {
                    lines.push(format!(
                        "{}: endpoint changed; login required",
                        safe_display(&server.id)
                    ));
                }
                None => lines.push(format!("{}: not authenticated", safe_display(&server.id))),
            }
        }
        Ok(lines)
    }

    fn lock_path(&self) -> PathBuf {
        self.directory.join("mcp-auth.json.lock")
    }

    fn acquire_lock(
        &self,
        create_parent: bool,
        cancellation: &ProcessCancellation,
        deadline: Instant,
    ) -> Result<LockedStore, McpOAuthError> {
        if create_parent {
            self.ensure_private_directory()?;
        } else if !self.directory.exists() {
            return Err(McpOAuthError::GrantChanged);
        } else {
            self.validate_private_directory()?;
        }
        let lock_path = self.lock_path();
        if let Ok(metadata) = fs::symlink_metadata(&lock_path)
            && (metadata.file_type().is_symlink()
                || !metadata.is_file()
                || metadata.permissions().mode() & 0o077 != 0)
        {
            return Err(McpOAuthError::StorePermissions);
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .map_err(|_| McpOAuthError::Io)?;
        let metadata = file.metadata().map_err(|_| McpOAuthError::Io)?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(McpOAuthError::StorePermissions);
        }
        loop {
            if cancellation.is_cancelled() {
                return Err(McpOAuthError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(McpOAuthError::StoreBusy);
            }
            match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => break,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(
                        LOCK_POLL.min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                Err(_) => return Err(McpOAuthError::Io),
            }
        }
        let document = self.read_document()?.unwrap_or_default();
        if document.version != STORE_VERSION {
            return Err(McpOAuthError::StoreCorrupt);
        }
        Ok(LockedStore {
            store: self.clone(),
            _lock_file: file,
            document,
        })
    }

    fn read_document(&self) -> Result<Option<StoreDocument>, McpOAuthError> {
        let metadata = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(McpOAuthError::Io),
        };
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(McpOAuthError::StorePermissions);
        }
        let mut file = File::open(&self.path).map_err(|_| McpOAuthError::Io)?;
        let mut bytes = SecretBuffer(Vec::with_capacity(MAX_STORE_BYTES.min(8192)));
        Read::by_ref(&mut file)
            .take((MAX_STORE_BYTES + 1) as u64)
            .read_to_end(&mut bytes.0)
            .map_err(|_| McpOAuthError::Io)?;
        if bytes.0.len() > MAX_STORE_BYTES {
            return Err(McpOAuthError::StoreTooLarge);
        }
        let document: StoreDocument =
            serde_json::from_slice(&bytes.0).map_err(|_| McpOAuthError::StoreCorrupt)?;
        if document.version != STORE_VERSION {
            return Err(McpOAuthError::StoreCorrupt);
        }
        Ok(Some(document))
    }

    fn write_document(&self, document: &StoreDocument) -> Result<(), McpOAuthError> {
        self.ensure_private_directory()?;
        let mut bytes =
            SecretBuffer(serde_json::to_vec(document).map_err(|_| McpOAuthError::StoreCorrupt)?);
        bytes.0.push(b'\n');
        if bytes.0.len() > MAX_STORE_BYTES {
            return Err(McpOAuthError::StoreTooLarge);
        }
        let temporary = temporary_path(&self.path);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(|_| McpOAuthError::Io)?;
        let result = (|| {
            file.write_all(&bytes.0).map_err(|_| McpOAuthError::Io)?;
            file.sync_all().map_err(|_| McpOAuthError::Io)?;
            drop(file);
            fs::rename(&temporary, &self.path).map_err(|_| McpOAuthError::Io)?;
            File::open(&self.directory)
                .and_then(|directory| directory.sync_all())
                .map_err(|_| McpOAuthError::Io)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    fn ensure_private_directory(&self) -> Result<(), McpOAuthError> {
        if self.directory.starts_with(&self.workspace_root) {
            return Err(McpOAuthError::StoreInsideWorkspace);
        }
        let mut missing = Vec::new();
        let mut ancestor = self.directory.clone();
        while !ancestor.exists() {
            missing.push(ancestor.clone());
            let Some(parent) = ancestor.parent() else {
                return Err(McpOAuthError::StorePathUnavailable);
            };
            ancestor = parent.to_path_buf();
        }
        let ancestor =
            fs::canonicalize(&ancestor).map_err(|_| McpOAuthError::StorePathUnavailable)?;
        let mut current = ancestor.clone();
        for directory in missing.into_iter().rev() {
            let name = directory
                .file_name()
                .ok_or(McpOAuthError::StorePathUnavailable)?;
            current.push(name);
            if current.starts_with(&self.workspace_root) {
                return Err(McpOAuthError::StoreInsideWorkspace);
            }
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&current) {
                Ok(()) => {
                    File::open(current.parent().ok_or(McpOAuthError::Io)?)
                        .and_then(|parent| parent.sync_all())
                        .map_err(|_| McpOAuthError::Io)?;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err(McpOAuthError::Io),
            }
        }
        self.validate_private_directory()
    }

    fn validate_private_directory(&self) -> Result<(), McpOAuthError> {
        let metadata = fs::symlink_metadata(&self.directory).map_err(|_| McpOAuthError::Io)?;
        if metadata.file_type().is_symlink()
            || !metadata.is_dir()
            || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(McpOAuthError::StorePermissions);
        }
        let canonical = fs::canonicalize(&self.directory).map_err(|_| McpOAuthError::Io)?;
        if canonical.starts_with(&self.workspace_root) {
            return Err(McpOAuthError::StoreInsideWorkspace);
        }
        Ok(())
    }
}

fn status(state: GrantState) -> StoredGrantStatus {
    match state {
        GrantState::Active => StoredGrantStatus::Active,
        GrantState::RefreshUncertain => StoredGrantStatus::RefreshUncertain,
        GrantState::ReauthRequired => StoredGrantStatus::ReauthRequired,
    }
}

fn persist_rotated_refresh(
    lock: &mut LockedStore,
    grant_index: usize,
    expected_grant_id: &str,
    old_refresh_token: &str,
    mut replacement: TokenResponse,
) -> Result<(), McpOAuthError> {
    let grant = lock
        .document
        .grants
        .get(grant_index)
        .ok_or(McpOAuthError::GrantChanged)?;
    if grant.grant_id != expected_grant_id || grant.state != GrantState::RefreshUncertain {
        return Err(McpOAuthError::GrantChanged);
    }
    let rotated_refresh = replacement
        .refresh_token
        .take()
        .ok_or(McpOAuthError::OAuthTokenInvalid)?;
    if rotated_refresh.as_str() == old_refresh_token {
        return Err(McpOAuthError::OAuthTokenInvalid);
    }
    let grant = &mut lock.document.grants[grant_index];
    grant.access_token = replacement.access_token;
    grant.refresh_token = Some(rotated_refresh);
    grant.expires_at_unix_ms = replacement.expires_at_unix_ms;
    grant.state = GrantState::Active;
    lock.persist()
}

fn resolve_without_creating(path: &Path) -> Result<PathBuf, McpOAuthError> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(McpOAuthError::StorePathUnavailable);
    }
    let mut missing = Vec::new();
    let mut ancestor = path.to_path_buf();
    while !ancestor.exists() {
        if fs::symlink_metadata(&ancestor).is_ok() {
            return Err(McpOAuthError::StorePathUnavailable);
        }
        let name = ancestor
            .file_name()
            .ok_or(McpOAuthError::StorePathUnavailable)?;
        missing.push(name.to_os_string());
        ancestor = ancestor
            .parent()
            .ok_or(McpOAuthError::StorePathUnavailable)?
            .to_path_buf();
    }
    let mut resolved =
        fs::canonicalize(&ancestor).map_err(|_| McpOAuthError::StorePathUnavailable)?;
    for name in missing.into_iter().rev() {
        resolved.push(name);
    }
    Ok(resolved)
}

fn temporary_path(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(
        ".{name}.codepursuit-{}-{}-{}.tmp",
        std::process::id(),
        now_millis().unwrap_or_default(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

fn now_millis() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

fn valid_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 16 * 1024
        && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn safe_display(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .take(128)
        .collect()
}

fn terminal_safe_text(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

struct OAuthHttpResponse {
    status: u16,
    headers: HeaderMap,
    body: SecretBuffer,
}

#[derive(Clone)]
struct OAuthChallenge {
    resource_metadata: Option<String>,
    scope: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResourceMetadataCandidate {
    metadata_url: String,
    resource_identity: String,
}

struct OAuthServerMetadata {
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: String,
    authorization_response_iss_parameter_supported: bool,
}

struct OAuthContext {
    resource: String,
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: String,
    scope: Option<Vec<String>>,
    authorization_response_iss_parameter_supported: bool,
}

struct TokenResponse {
    access_token: SecretBytes,
    refresh_token: Option<SecretBytes>,
    expires_at_unix_ms: Option<u64>,
}

#[derive(Deserialize)]
struct TokenResponseWire {
    access_token: SecretBytes,
    token_type: String,
    refresh_token: Option<SecretBytes>,
    expires_in: Option<u64>,
}

#[derive(Deserialize)]
struct ClientRegistrationResponse {
    client_id: String,
    redirect_uris: Vec<String>,
    token_endpoint_auth_method: String,
    #[serde(default)]
    client_secret: Option<Option<SecretBytes>>,
}

#[allow(
    clippy::too_many_arguments,
    reason = "Keep request, cancellation, egress, and deadline inputs explicit at this sensitive network boundary."
)]
fn oauth_http_request<R: Resolver>(
    resolver: R,
    method: Method,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    cancellation: &ProcessCancellation,
    egress_expires_at_unix_ms: u64,
    deadline: Instant,
) -> Result<OAuthHttpResponse, McpOAuthError> {
    validate_https_url(url, true)?;
    if body.len() > MAX_OAUTH_REQUEST_BYTES {
        return Err(McpOAuthError::OAuthRequestTooLarge);
    }
    ensure_egress(cancellation, egress_expires_at_unix_ms)?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(McpOAuthError::TimedOut);
    }
    let timeout = OAUTH_REQUEST_TIMEOUT.min(remaining);
    let socket_cancellation = cancellation.socket_cancellation();
    let config = Agent::config_builder()
        .https_only(true)
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .max_response_header_size(MAX_OAUTH_HEADER_BYTES)
        .timeout_resolve(Some(timeout))
        .timeout_connect(Some(timeout))
        .timeout_global(Some(timeout))
        .accept_encoding("identity")
        .build();
    let connector = ()
        .chain(AbortableTcpConnector::new(
            socket_cancellation,
            Duration::from_secs(3),
        ))
        .chain(RustlsConnector::default());
    let agent = Agent::with_parts(config, connector, resolver);
    let response = match method {
        Method::GET => {
            let mut request = agent.get(url);
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            request.call()
        }
        Method::POST => {
            let mut request = agent.post(url);
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            request.send(body)
        }
        _ => return Err(McpOAuthError::OAuthMetadataInvalid),
    }
    .map_err(|_| {
        if cancellation.is_cancelled() {
            McpOAuthError::Cancelled
        } else if Instant::now() >= deadline {
            McpOAuthError::TimedOut
        } else {
            McpOAuthError::OAuthDiscoveryFailed
        }
    })?;
    let (parts, mut response_body) = response.into_parts();
    let mut body = SecretBuffer(Vec::new());
    response_body
        .as_reader()
        .take((MAX_OAUTH_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut body.0)
        .map_err(|_| McpOAuthError::OAuthDiscoveryFailed)?;
    if body.0.len() > MAX_OAUTH_RESPONSE_BYTES {
        return Err(McpOAuthError::StoreTooLarge);
    }
    Ok(OAuthHttpResponse {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body,
    })
}

fn validate_https_url(value: &str, allow_query: bool) -> Result<Uri, McpOAuthError> {
    if value.is_empty() || value.len() > 4096 || value.contains(['#', '\r', '\n', '\0']) {
        return Err(McpOAuthError::OAuthMetadataInvalid);
    }
    let uri = value
        .parse::<Uri>()
        .map_err(|_| McpOAuthError::OAuthMetadataInvalid)?;
    if !uri
        .scheme_str()
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https"))
        || uri
            .authority()
            .is_none_or(|authority| authority.host().is_empty() || authority.as_str().contains('@'))
        || (!allow_query && uri.query().is_some())
    {
        return Err(McpOAuthError::OAuthMetadataInvalid);
    }
    Ok(uri)
}

fn resource_metadata_candidates(
    endpoint: &str,
) -> Result<Vec<ResourceMetadataCandidate>, McpOAuthError> {
    let endpoint = McpServerIdentity::canonical_http_endpoint(endpoint)
        .map_err(|_| McpOAuthError::OAuthMetadataInvalid)?;
    let uri = validate_https_url(&endpoint, false)?;
    let authority = uri.authority().ok_or(McpOAuthError::OAuthMetadataInvalid)?;
    let path = uri.path();
    let suffix = if path == "/" { "" } else { path };
    let path_candidate = ResourceMetadataCandidate {
        metadata_url: format!(
            "https://{}/.well-known/oauth-protected-resource{}",
            authority, suffix
        ),
        resource_identity: endpoint.clone(),
    };
    let root_candidate = ResourceMetadataCandidate {
        metadata_url: format!("https://{}/.well-known/oauth-protected-resource", authority),
        resource_identity: McpServerIdentity::canonical_http_endpoint(&format!(
            "https://{authority}/"
        ))
        .map_err(|_| McpOAuthError::OAuthMetadataInvalid)?,
    };
    Ok(
        if path_candidate.metadata_url == root_candidate.metadata_url {
            vec![path_candidate]
        } else {
            vec![path_candidate, root_candidate]
        },
    )
}

fn authorization_metadata_candidates(issuer: &str) -> Result<Vec<String>, McpOAuthError> {
    let uri = validate_https_url(issuer, false)?;
    let authority = uri.authority().ok_or(McpOAuthError::OAuthMetadataInvalid)?;
    let path = uri.path().trim_end_matches('/');
    let mut candidates = Vec::new();
    if path.is_empty() {
        candidates.push(format!(
            "https://{authority}/.well-known/oauth-authorization-server"
        ));
        candidates.push(format!(
            "https://{authority}/.well-known/openid-configuration"
        ));
    } else {
        candidates.push(format!(
            "https://{authority}/.well-known/oauth-authorization-server{path}"
        ));
        candidates.push(format!(
            "https://{authority}/.well-known/openid-configuration{path}"
        ));
        candidates.push(format!(
            "https://{authority}{path}/.well-known/openid-configuration"
        ));
    }
    let mut seen = BTreeSet::new();
    candidates.retain(|candidate| seen.insert(candidate.clone()));
    Ok(candidates)
}

fn discover_oauth(
    server: &McpServerConfig,
    endpoint: &str,
    cancellation: &ProcessCancellation,
) -> Result<OAuthContext, McpOAuthError> {
    let deadline = Instant::now() + OAUTH_TOTAL_TIMEOUT;
    let protocol = server
        .protocol_version
        .as_deref()
        .unwrap_or(MCP_PROTOCOL_VERSION);
    let protocol = McpProtocolVersion::parse(protocol).ok_or(McpOAuthError::InvalidServer)?;
    let (probe, probe_headers) = mcp_oauth_probe_request(protocol);
    let response = oauth_http_request(
        PublicAddressResolver::<DefaultResolver>::default(),
        Method::POST,
        endpoint,
        &probe_headers,
        &serde_json::to_vec(&probe).map_err(|_| McpOAuthError::OAuthDiscoveryFailed)?,
        cancellation,
        server.egress_expires_at_unix_ms.unwrap_or_default(),
        deadline,
    )?;
    if response.status != 401 {
        return Err(McpOAuthError::OAuthDiscoveryFailed);
    }
    let challenge = parse_bearer_challenge(&response.headers)?;
    let egress_expires_at_unix_ms = server.egress_expires_at_unix_ms.unwrap_or_default();
    let (metadata, canonical_resource) = fetch_resource_metadata(
        endpoint,
        challenge.resource_metadata.as_deref(),
        cancellation,
        egress_expires_at_unix_ms,
        deadline,
    )?;
    let issuers = metadata
        .get("authorization_servers")
        .and_then(Value::as_array)
        .filter(|issuers| !issuers.is_empty())
        .ok_or(McpOAuthError::OAuthMetadataInvalid)?;
    let mut validated_issuers = Vec::with_capacity(issuers.len());
    let mut seen_issuers = BTreeSet::new();
    for issuer in issuers {
        let issuer = issuer.as_str().ok_or(McpOAuthError::OAuthMetadataInvalid)?;
        validate_https_url(issuer, false)?;
        if !seen_issuers.insert(issuer.to_owned()) {
            return Err(McpOAuthError::OAuthMetadataInvalid);
        }
        validated_issuers.push(issuer.to_owned());
    }
    // This first slice follows the resource server's declared order and displays the selected
    // issuer to the user before authorization. No issuer is inferred from the endpoint host.
    let issuer = validated_issuers
        .first()
        .cloned()
        .ok_or(McpOAuthError::OAuthMetadataInvalid)?;
    let metadata_scope = parse_scopes(metadata.get("scopes_supported"))?;
    let scope = challenge.scope.or(metadata_scope);
    let server_metadata = fetch_authorization_server_metadata(
        &issuer,
        cancellation,
        egress_expires_at_unix_ms,
        deadline,
    )?;
    Ok(OAuthContext {
        resource: canonical_resource,
        issuer,
        authorization_endpoint: server_metadata.authorization_endpoint,
        token_endpoint: server_metadata.token_endpoint,
        registration_endpoint: server_metadata.registration_endpoint,
        scope,
        authorization_response_iss_parameter_supported: server_metadata
            .authorization_response_iss_parameter_supported,
    })
}

fn mcp_oauth_probe_request(
    protocol: McpProtocolVersion,
) -> (Value, Vec<(&'static str, &'static str)>) {
    let mut headers = vec![
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
    ];
    let request = match protocol {
        McpProtocolVersion::V2025_11_25 => json!({
            "jsonrpc": "2.0",
            "id": "codepursuit-oauth-probe",
            "method": "initialize",
            "params": {
                "protocolVersion": protocol.as_str(),
                "capabilities": {},
                "clientInfo": {
                    "name": MCP_CLIENT_NAME,
                    "version": MCP_CLIENT_VERSION,
                },
            },
        }),
        McpProtocolVersion::V2026_07_28 => {
            headers.push(("MCP-Protocol-Version", protocol.as_str()));
            headers.push(("Mcp-Method", "server/discover"));
            json!({
                "jsonrpc": "2.0",
                "id": "codepursuit-oauth-probe",
                "method": "server/discover",
                "params": {},
            })
        }
    };
    (request, headers)
}

fn validate_resource_metadata_identity(
    metadata: &Value,
    expected_resource: &str,
) -> Result<String, McpOAuthError> {
    let resource = metadata
        .get("resource")
        .and_then(Value::as_str)
        .ok_or(McpOAuthError::OAuthMetadataInvalid)?;
    let resource = McpServerIdentity::canonical_http_endpoint(resource)
        .map_err(|_| McpOAuthError::OAuthMetadataInvalid)?;
    let expected = McpServerIdentity::canonical_http_endpoint(expected_resource)
        .map_err(|_| McpOAuthError::OAuthMetadataInvalid)?;
    if resource != expected {
        return Err(McpOAuthError::OAuthMetadataInvalid);
    }
    Ok(resource)
}

fn fetch_resource_metadata(
    endpoint: &str,
    challenge_url: Option<&str>,
    cancellation: &ProcessCancellation,
    egress_expires_at_unix_ms: u64,
    deadline: Instant,
) -> Result<(Value, String), McpOAuthError> {
    let candidates = if let Some(url) = challenge_url {
        validate_https_url(url, true)?;
        vec![ResourceMetadataCandidate {
            metadata_url: url.to_owned(),
            resource_identity: endpoint.to_owned(),
        }]
    } else {
        resource_metadata_candidates(endpoint)?
    };
    for candidate in candidates {
        let response = oauth_http_request(
            PublicAddressResolver::<DefaultResolver>::default(),
            Method::GET,
            &candidate.metadata_url,
            &[("Accept", "application/json")],
            &[],
            cancellation,
            egress_expires_at_unix_ms,
            deadline,
        )?;
        if matches!(response.status, 404 | 410) && challenge_url.is_none() {
            continue;
        }
        if response.status != 200 {
            return Err(McpOAuthError::OAuthMetadataInvalid);
        }
        let metadata = parse_json_response(response)?;
        let resource =
            validate_resource_metadata_identity(&metadata, &candidate.resource_identity)?;
        return Ok((metadata, resource));
    }
    Err(McpOAuthError::OAuthDiscoveryFailed)
}

fn fetch_authorization_server_metadata(
    issuer: &str,
    cancellation: &ProcessCancellation,
    egress_expires_at_unix_ms: u64,
    deadline: Instant,
) -> Result<OAuthServerMetadata, McpOAuthError> {
    for candidate in authorization_metadata_candidates(issuer)? {
        let response = oauth_http_request(
            PublicAddressResolver::<DefaultResolver>::default(),
            Method::GET,
            &candidate,
            &[("Accept", "application/json")],
            &[],
            cancellation,
            egress_expires_at_unix_ms,
            deadline,
        )?;
        if matches!(response.status, 404 | 410) {
            continue;
        }
        if response.status != 200 {
            return Err(McpOAuthError::OAuthMetadataInvalid);
        }
        let value = parse_json_response(response)?;
        if value.get("issuer").and_then(Value::as_str) != Some(issuer) {
            return Err(McpOAuthError::OAuthMetadataInvalid);
        }
        let response_types = string_array_field(&value, "response_types_supported")?;
        let pkce_methods = string_array_field(&value, "code_challenge_methods_supported")?;
        let token_auth_methods =
            string_array_field(&value, "token_endpoint_auth_methods_supported")?;
        if !response_types.iter().any(|kind| kind == "code")
            || !pkce_methods.iter().any(|method| method == "S256")
            || !token_auth_methods.iter().any(|method| method == "none")
        {
            return Err(McpOAuthError::OAuthMetadataInvalid);
        }
        let authorization_endpoint = required_https_endpoint(&value, "authorization_endpoint")?;
        let token_endpoint = required_https_endpoint(&value, "token_endpoint")?;
        let registration_endpoint = required_https_endpoint(&value, "registration_endpoint")?;
        let iss_supported = value
            .get("authorization_response_iss_parameter_supported")
            .map(|value| value.as_bool().ok_or(McpOAuthError::OAuthMetadataInvalid))
            .transpose()?
            .unwrap_or(false);
        return Ok(OAuthServerMetadata {
            authorization_endpoint,
            token_endpoint,
            registration_endpoint,
            authorization_response_iss_parameter_supported: iss_supported,
        });
    }
    Err(McpOAuthError::OAuthDiscoveryFailed)
}

fn parse_json_response(response: OAuthHttpResponse) -> Result<Value, McpOAuthError> {
    let content_type = response
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or_default().trim());
    if !content_type.is_some_and(|value| value.eq_ignore_ascii_case("application/json")) {
        return Err(McpOAuthError::OAuthMetadataInvalid);
    }
    let value: Value = serde_json::from_slice(&response.body.0)
        .map_err(|_| McpOAuthError::OAuthMetadataInvalid)?;
    if !value.is_object() {
        return Err(McpOAuthError::OAuthMetadataInvalid);
    }
    Ok(value)
}

fn string_array_field(value: &Value, field: &'static str) -> Result<Vec<String>, McpOAuthError> {
    value
        .get(field)
        .and_then(Value::as_array)
        .ok_or(McpOAuthError::OAuthMetadataInvalid)?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or(McpOAuthError::OAuthMetadataInvalid)
        })
        .collect()
}

fn required_https_endpoint(value: &Value, field: &'static str) -> Result<String, McpOAuthError> {
    let endpoint = value
        .get(field)
        .and_then(Value::as_str)
        .ok_or(McpOAuthError::OAuthMetadataInvalid)?;
    validate_https_url(endpoint, true)?;
    Ok(endpoint.to_owned())
}

fn parse_scopes(value: Option<&Value>) -> Result<Option<Vec<String>>, McpOAuthError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let values = value
        .as_array()
        .ok_or(McpOAuthError::OAuthMetadataInvalid)?;
    let mut scopes = Vec::with_capacity(values.len());
    let mut seen = BTreeSet::new();
    for value in values {
        let value = value.as_str().ok_or(McpOAuthError::OAuthMetadataInvalid)?;
        if !valid_scope_token(value) || !seen.insert(value.to_owned()) {
            return Err(McpOAuthError::OAuthMetadataInvalid);
        }
        scopes.push(value.to_owned());
    }
    Ok(Some(scopes))
}

fn valid_scope_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| matches!(byte, 0x21 | 0x23..=0x5b | 0x5d..=0x7e))
}

fn parse_bearer_challenge(headers: &HeaderMap) -> Result<OAuthChallenge, McpOAuthError> {
    let mut challenge = OAuthChallenge {
        resource_metadata: None,
        scope: None,
    };
    let mut found_bearer = false;
    let mut found_header = false;
    for header in headers.get_all("www-authenticate").iter() {
        found_header = true;
        let value = header
            .to_str()
            .map_err(|_| McpOAuthError::OAuthMetadataInvalid)?;
        if value.len() > MAX_OAUTH_HEADER_BYTES {
            return Err(McpOAuthError::StoreTooLarge);
        }
        let mut current_bearer = false;
        for segment in auth_header_segments(value)? {
            let segment = segment.trim();
            if segment.is_empty() {
                return Err(McpOAuthError::OAuthMetadataInvalid);
            }
            let split = segment.find(char::is_whitespace);
            let first = split.map_or(segment, |split| &segment[..split]);
            if !first.contains('=') {
                current_bearer = first.eq_ignore_ascii_case("bearer");
                if current_bearer {
                    if found_bearer {
                        return Err(McpOAuthError::OAuthMetadataInvalid);
                    }
                    found_bearer = true;
                }
                if let Some(split) = split {
                    let parameters = segment[split..].trim();
                    if !parameters.is_empty() {
                        if !current_bearer {
                            // Non-Bearer challenge parameters are parsed for syntax only.
                            parse_auth_parameter(parameters)?;
                        } else {
                            collect_bearer_parameter(parameters, &mut challenge)?;
                        }
                    }
                } else if first.is_empty() {
                    return Err(McpOAuthError::OAuthMetadataInvalid);
                }
            } else if current_bearer {
                // A comma can continue the current challenge's auth-param list. Keep the
                // challenge kind across comma-separated parameters instead of treating each
                // parameter as a new challenge.
                collect_bearer_parameter(segment, &mut challenge)?;
            } else {
                parse_auth_parameter(segment)?;
            }
        }
    }
    if !found_header {
        return Ok(challenge);
    }
    if !found_bearer {
        return Err(McpOAuthError::OAuthMetadataInvalid);
    }
    Ok(challenge)
}

fn auth_header_segments(value: &str) -> Result<Vec<String>, McpOAuthError> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (index, character) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => {
                segments.push(value[start..index].to_owned());
                start = index + 1;
            }
            character if character.is_control() && character != '\t' => {
                return Err(McpOAuthError::OAuthMetadataInvalid);
            }
            _ => {}
        }
    }
    if quoted || escaped {
        return Err(McpOAuthError::OAuthMetadataInvalid);
    }
    segments.push(value[start..].to_owned());
    Ok(segments)
}

fn collect_bearer_parameter(
    parameter: &str,
    challenge: &mut OAuthChallenge,
) -> Result<(), McpOAuthError> {
    let (name, value) = parse_auth_parameter(parameter)?;
    match name.to_ascii_lowercase().as_str() {
        "resource_metadata" => {
            if challenge.resource_metadata.is_some() {
                return Err(McpOAuthError::OAuthMetadataInvalid);
            }
            validate_https_url(&value, true)?;
            challenge.resource_metadata = Some(value);
        }
        "scope" => {
            if challenge.scope.is_some() {
                return Err(McpOAuthError::OAuthMetadataInvalid);
            }
            let mut scopes = Vec::new();
            let mut seen = BTreeSet::new();
            for scope in value.split_whitespace() {
                if !valid_scope_token(scope) || !seen.insert(scope.to_owned()) {
                    return Err(McpOAuthError::OAuthMetadataInvalid);
                }
                scopes.push(scope.to_owned());
            }
            if scopes.is_empty() {
                return Err(McpOAuthError::OAuthMetadataInvalid);
            }
            challenge.scope = Some(scopes);
        }
        _ => {}
    }
    Ok(())
}

fn parse_auth_parameter(value: &str) -> Result<(String, String), McpOAuthError> {
    let (name, value) = value
        .split_once('=')
        .ok_or(McpOAuthError::OAuthMetadataInvalid)?;
    let name = name.trim();
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
    {
        return Err(McpOAuthError::OAuthMetadataInvalid);
    }
    let value = value.trim();
    let parsed = if value.starts_with('"') {
        if !value.ends_with('"') || value.len() < 2 {
            return Err(McpOAuthError::OAuthMetadataInvalid);
        }
        let mut decoded = String::new();
        let mut chars = value[1..value.len() - 1].chars();
        while let Some(character) = chars.next() {
            if character == '\\' {
                let escaped = chars.next().ok_or(McpOAuthError::OAuthMetadataInvalid)?;
                if !escaped.is_ascii() || escaped.is_control() {
                    return Err(McpOAuthError::OAuthMetadataInvalid);
                }
                decoded.push(escaped);
            } else {
                if character == '"' || character.is_control() {
                    return Err(McpOAuthError::OAuthMetadataInvalid);
                }
                decoded.push(character);
            }
        }
        decoded
    } else {
        if value.is_empty()
            || !value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~:/?[]@".contains(&byte)
            })
        {
            return Err(McpOAuthError::OAuthMetadataInvalid);
        }
        value.to_owned()
    };
    Ok((name.to_owned(), parsed))
}

pub(crate) fn run_mcp_auth_command(
    config: &ProductConfig,
    command: McpAuthCommand,
    server_id: Option<&str>,
    cancellation: ProcessCancellation,
    output: &mut dyn Write,
) -> Result<(), McpOAuthError> {
    let servers = config.mcp_servers();
    if let Some(server_id) = server_id
        && !servers.iter().any(|server| server.id == server_id)
    {
        return Err(McpOAuthError::InvalidServer);
    }
    if let Some(server_id) = server_id
        && !servers.iter().any(|server| {
            server.id == server_id && server.transport.as_deref() == Some("streamable_http")
        })
    {
        return Err(McpOAuthError::InvalidServer);
    }
    let store = McpOAuthStore::for_workspace(config.workspace_root())?;
    match command {
        McpAuthCommand::Status => {
            let lines = store.status_lines(server_id, servers)?;
            if lines.is_empty() {
                writeln!(output, "No configured remote MCP servers.")
                    .map_err(|_| McpOAuthError::Io)?;
            }
            for line in lines {
                writeln!(output, "{line}").map_err(|_| McpOAuthError::Io)?;
            }
            Ok(())
        }
        McpAuthCommand::Logout => {
            let id = server_id.ok_or(McpOAuthError::InvalidServer)?;
            let server = servers
                .iter()
                .find(|server| server.id == id)
                .ok_or(McpOAuthError::InvalidServer)?;
            if server.transport.as_deref() != Some("streamable_http") {
                return Err(McpOAuthError::InvalidServer);
            }
            if server.credential_env.is_some() {
                return Err(McpOAuthError::StaticCredentialConfigured);
            }
            store.remove_server(id, &cancellation)?;
            writeln!(output, "{}: logged out locally", safe_display(id))
                .map_err(|_| McpOAuthError::Io)
        }
        McpAuthCommand::Login => {
            let id = server_id.ok_or(McpOAuthError::InvalidServer)?;
            let server = servers
                .iter()
                .find(|server| server.id == id)
                .ok_or(McpOAuthError::InvalidServer)?;
            login(&store, server, cancellation, output)
        }
    }
}

fn login(
    store: &McpOAuthStore,
    server: &McpServerConfig,
    cancellation: ProcessCancellation,
    output: &mut dyn Write,
) -> Result<(), McpOAuthError> {
    if server.transport.as_deref() != Some("streamable_http") {
        return Err(McpOAuthError::InvalidServer);
    }
    if server.credential_env.is_some() {
        return Err(McpOAuthError::StaticCredentialConfigured);
    }
    let endpoint =
        McpServerIdentity::canonical_http_endpoint(server.url.as_deref().unwrap_or_default())
            .map_err(|_| McpOAuthError::InvalidServer)?;
    let egress_expires_at_unix_ms = server.egress_expires_at_unix_ms.unwrap_or_default();
    ensure_egress(&cancellation, egress_expires_at_unix_ms)?;
    let context = discover_oauth(server, &endpoint, &cancellation)?;

    let state = random_text(32)?;
    let verifier = SecretBytes::new(random_text(32)?);
    let code_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_str().as_bytes()));
    let callback_path = format!("/codepursuit/oauth/{}", random_text(18)?);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| McpOAuthError::Io)?;
    listener
        .set_nonblocking(true)
        .map_err(|_| McpOAuthError::Io)?;
    let port = listener.local_addr().map_err(|_| McpOAuthError::Io)?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}{callback_path}");

    let client_id = register_public_client(
        &context,
        &redirect_uri,
        &cancellation,
        egress_expires_at_unix_ms,
    )?;
    let authorization_url =
        authorization_url(&context, &client_id, &redirect_uri, &state, &code_challenge)?;
    write_authorization_prompt(output, &server.id, &context, &authorization_url)?;
    output.flush().map_err(|_| McpOAuthError::Io)?;

    let callback_deadline = Instant::now() + CALLBACK_TIMEOUT;
    let callback = wait_for_callback(
        listener,
        &callback_path,
        port,
        &state,
        &context.issuer,
        context.authorization_response_iss_parameter_supported,
        &cancellation,
        callback_deadline,
    )?;
    let code = callback.code;
    let mut body = form_body(&[
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("client_id", &client_id),
        ("redirect_uri", &redirect_uri),
        ("code_verifier", verifier.as_str()),
        ("resource", &context.resource),
    ]);
    let token_response = oauth_http_request(
        PublicAddressResolver::<DefaultResolver>::default(),
        Method::POST,
        &context.token_endpoint,
        &[
            ("Accept", "application/json"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        &body.0,
        &cancellation,
        egress_expires_at_unix_ms,
        Instant::now() + OAUTH_TOTAL_TIMEOUT,
    );
    body.0.fill(0);
    let token_response = parse_token_response(token_response)?;
    let grant = StoredGrant {
        server_id: server.id.clone(),
        endpoint,
        resource: context.resource,
        issuer: context.issuer,
        token_endpoint: context.token_endpoint,
        client_id,
        redirect_uri,
        grant_id: random_text(24)?,
        access_token: token_response.access_token,
        refresh_token: token_response.refresh_token,
        expires_at_unix_ms: token_response.expires_at_unix_ms,
        state: GrantState::Active,
    };
    store.put_grant(grant, &cancellation)?;
    writeln!(
        output,
        "{}: OAuth login complete; reopen the Session to use its tools",
        safe_display(&server.id)
    )
    .map_err(|_| McpOAuthError::Io)
}

fn write_authorization_prompt(
    output: &mut dyn Write,
    server_id: &str,
    context: &OAuthContext,
    authorization_url: &str,
) -> Result<(), McpOAuthError> {
    writeln!(output, "MCP server: {}", safe_display(server_id)).map_err(|_| McpOAuthError::Io)?;
    writeln!(
        output,
        "Authorization server: {}",
        safe_display(&context.issuer)
    )
    .map_err(|_| McpOAuthError::Io)?;
    writeln!(
        output,
        "Protected resource: {}",
        safe_display(&context.resource)
    )
    .map_err(|_| McpOAuthError::Io)?;
    if let Some(scopes) = &context.scope {
        writeln!(
            output,
            "Requested scopes: {}",
            terminal_safe_text(&scopes.join(" "))
        )
        .map_err(|_| McpOAuthError::Io)?;
    } else {
        writeln!(output, "Requested scopes: none specified by the server")
            .map_err(|_| McpOAuthError::Io)?;
    }
    writeln!(
        output,
        "Open this URL in your browser; CodePursuit will not open a browser automatically:"
    )
    .map_err(|_| McpOAuthError::Io)?;
    writeln!(output, "{}", terminal_safe_text(authorization_url)).map_err(|_| McpOAuthError::Io)
}

fn register_public_client(
    context: &OAuthContext,
    redirect_uri: &str,
    cancellation: &ProcessCancellation,
    egress_expires_at_unix_ms: u64,
) -> Result<String, McpOAuthError> {
    let registration = json!({
        "client_name": "CodePursuit",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none"
    });
    let body =
        serde_json::to_vec(&registration).map_err(|_| McpOAuthError::OAuthRegistrationFailed)?;
    let response = oauth_http_request(
        PublicAddressResolver::<DefaultResolver>::default(),
        Method::POST,
        &context.registration_endpoint,
        &[
            ("Accept", "application/json"),
            ("Content-Type", "application/json"),
        ],
        &body,
        cancellation,
        egress_expires_at_unix_ms,
        Instant::now() + OAUTH_TOTAL_TIMEOUT,
    )?;
    if !matches!(response.status, 200 | 201) {
        return Err(McpOAuthError::OAuthRegistrationFailed);
    }
    let content_type = response
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or_default().trim());
    if !content_type.is_some_and(|value| value.eq_ignore_ascii_case("application/json")) {
        return Err(McpOAuthError::OAuthRegistrationFailed);
    }
    let parsed = serde_json::from_slice::<ClientRegistrationResponse>(&response.body.0);
    drop(response);
    let registration = parsed.map_err(|_| McpOAuthError::OAuthRegistrationFailed)?;
    if registration.client_secret.is_some()
        || registration.token_endpoint_auth_method != "none"
        || registration.redirect_uris != [redirect_uri]
        || !valid_token(&registration.client_id)
    {
        return Err(McpOAuthError::OAuthRegistrationFailed);
    }
    Ok(registration.client_id)
}

fn authorization_url(
    context: &OAuthContext,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    code_challenge: &str,
) -> Result<String, McpOAuthError> {
    validate_https_url(&context.authorization_endpoint, true)?;
    let mut parameters = vec![
        ("response_type", "code".to_owned()),
        ("client_id", client_id.to_owned()),
        ("redirect_uri", redirect_uri.to_owned()),
        ("code_challenge", code_challenge.to_owned()),
        ("code_challenge_method", "S256".to_owned()),
        ("state", state.to_owned()),
        ("resource", context.resource.clone()),
    ];
    if let Some(scope) = &context.scope
        && !scope.is_empty()
    {
        parameters.push(("scope", scope.join(" ")));
    }
    let query = encode_form(
        parameters
            .iter()
            .map(|(name, value)| (*name, value.as_str())),
    );
    let separator = if context.authorization_endpoint.contains('?') {
        '&'
    } else {
        '?'
    };
    Ok(format!(
        "{}{separator}{query}",
        context.authorization_endpoint
    ))
}

fn refresh_grant(
    token_endpoint: &str,
    resource: &str,
    client_id: &str,
    refresh_token: &str,
    egress_expires_at_unix_ms: u64,
    cancellation: &ProcessCancellation,
    deadline: Instant,
) -> Result<TokenResponse, McpOAuthError> {
    ensure_egress(cancellation, egress_expires_at_unix_ms)?;
    let mut body = form_body(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
        ("resource", resource),
    ]);
    let result = oauth_http_request(
        PublicAddressResolver::<DefaultResolver>::default(),
        Method::POST,
        token_endpoint,
        &[
            ("Accept", "application/json"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        &body.0,
        cancellation,
        egress_expires_at_unix_ms,
        deadline,
    );
    body.0.fill(0);
    let token = parse_token_response(result)?;
    let Some(rotated) = token.refresh_token.as_ref() else {
        return Err(McpOAuthError::OAuthTokenInvalid);
    };
    if rotated.as_str() == refresh_token {
        return Err(McpOAuthError::OAuthTokenInvalid);
    }
    Ok(token)
}

fn parse_token_response(
    response: Result<OAuthHttpResponse, McpOAuthError>,
) -> Result<TokenResponse, McpOAuthError> {
    let response = response.map_err(|_| McpOAuthError::OAuthAuthorizationFailed)?;
    if response.status != 200 {
        return Err(McpOAuthError::OAuthAuthorizationFailed);
    }
    let content_type = response
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or_default().trim());
    if !content_type.is_some_and(|value| value.eq_ignore_ascii_case("application/json")) {
        return Err(McpOAuthError::OAuthTokenInvalid);
    }
    let parsed = serde_json::from_slice::<TokenResponseWire>(&response.body.0);
    drop(response);
    let wire = parsed.map_err(|_| McpOAuthError::OAuthTokenInvalid)?;
    if !wire.token_type.eq_ignore_ascii_case("Bearer")
        || wire.access_token.as_str().len() > MAX_ACCESS_TOKEN_BYTES
    {
        return Err(McpOAuthError::OAuthTokenInvalid);
    }
    let expires_at_unix_ms = match wire.expires_in {
        Some(seconds) if seconds > 0 && seconds <= MAX_TOKEN_LIFETIME_SECONDS => Some(
            now_millis()
                .and_then(|now| now.checked_add(seconds.saturating_mul(1000)))
                .ok_or(McpOAuthError::OAuthTokenInvalid)?,
        ),
        Some(_) => return Err(McpOAuthError::OAuthTokenInvalid),
        None => None,
    };
    Ok(TokenResponse {
        access_token: wire.access_token,
        refresh_token: wire.refresh_token,
        expires_at_unix_ms,
    })
}

fn form_body(fields: &[(&str, &str)]) -> SecretBuffer {
    SecretBuffer(encode_form(fields.iter().copied()).into_bytes())
}

fn encode_form<'a>(fields: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut encoded = String::new();
    for (index, (name, value)) in fields.into_iter().enumerate() {
        if index > 0 {
            encoded.push('&');
        }
        encode_form_part(name, &mut encoded);
        encoded.push('=');
        encode_form_part(value, &mut encoded);
    }
    encoded
}

fn encode_form_part(value: &str, output: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'*' | b'-' | b'.' | b'_') {
            output.push(char::from(byte));
        } else if byte == b' ' {
            output.push('+');
        } else {
            output.push('%');
            output.push(char::from(HEX[(byte >> 4) as usize]));
            output.push(char::from(HEX[(byte & 0x0f) as usize]));
        }
    }
}

fn random_text(bytes: usize) -> Result<String, McpOAuthError> {
    let mut random = vec![0u8; bytes];
    File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut random))
        .map_err(|_| McpOAuthError::Io)?;
    let encoded = URL_SAFE_NO_PAD.encode(&random);
    random.fill(0);
    Ok(encoded)
}

fn ensure_egress(
    cancellation: &ProcessCancellation,
    egress_expires_at_unix_ms: u64,
) -> Result<(), McpOAuthError> {
    if cancellation.is_cancelled() {
        return Err(McpOAuthError::Cancelled);
    }
    if now_millis().is_none_or(|now| now >= egress_expires_at_unix_ms) {
        return Err(McpOAuthError::EgressExpired);
    }
    Ok(())
}

struct AuthorizationCallback {
    code: SecretBytes,
}

#[allow(
    clippy::too_many_arguments,
    reason = "Keep the one-shot callback's path, issuer, state, cancellation, and deadline bindings explicit."
)]
fn wait_for_callback(
    listener: TcpListener,
    callback_path: &str,
    port: u16,
    expected_state: &str,
    expected_issuer: &str,
    require_issuer: bool,
    cancellation: &ProcessCancellation,
    deadline: Instant,
) -> Result<AuthorizationCallback, McpOAuthError> {
    let expected_host = format!("127.0.0.1:{port}");
    loop {
        if cancellation.is_cancelled() {
            return Err(McpOAuthError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(McpOAuthError::TimedOut);
        }
        match listener.accept() {
            Ok((mut stream, peer)) => {
                if !peer.ip().is_loopback() {
                    write_callback_response(&mut stream, false);
                    return Err(McpOAuthError::OAuthCallbackInvalid);
                }
                stream
                    .set_read_timeout(Some(Duration::from_millis(200)))
                    .map_err(|_| McpOAuthError::Io)?;
                let request = read_callback_request(&mut stream, cancellation, deadline);
                let result = request.and_then(|request| {
                    validate_callback_request(
                        &request,
                        callback_path,
                        &expected_host,
                        expected_state,
                        expected_issuer,
                        require_issuer,
                    )
                });
                write_callback_response(&mut stream, result.is_ok());
                return result;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(LOCK_POLL);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(McpOAuthError::Io),
        }
    }
}

struct CallbackRequest {
    target: SecretBytes,
    host: String,
    content_length: Option<String>,
    transfer_encoding: Option<String>,
}

fn read_callback_request(
    stream: &mut TcpStream,
    cancellation: &ProcessCancellation,
    deadline: Instant,
) -> Result<CallbackRequest, McpOAuthError> {
    let mut bytes = SecretBuffer(Vec::new());
    let mut chunk = [0u8; 1024];
    loop {
        if cancellation.is_cancelled() {
            return Err(McpOAuthError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(McpOAuthError::TimedOut);
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Err(McpOAuthError::OAuthCallbackInvalid),
            Ok(count) => {
                bytes.0.extend_from_slice(&chunk[..count]);
                if bytes.0.len() > MAX_CALLBACK_BYTES {
                    return Err(McpOAuthError::OAuthCallbackInvalid);
                }
                if bytes.0.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => return Err(McpOAuthError::OAuthCallbackInvalid),
        }
    }
    let header_end = bytes
        .0
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or(McpOAuthError::OAuthCallbackInvalid)?;
    if header_end + 4 != bytes.0.len() {
        return Err(McpOAuthError::OAuthCallbackInvalid);
    }
    let text = std::str::from_utf8(&bytes.0[..header_end])
        .map_err(|_| McpOAuthError::OAuthCallbackInvalid)?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().ok_or(McpOAuthError::OAuthCallbackInvalid)?;
    let mut request_parts = request_line.split_ascii_whitespace();
    if request_parts.next() != Some("GET") {
        return Err(McpOAuthError::OAuthCallbackInvalid);
    }
    let target = request_parts
        .next()
        .ok_or(McpOAuthError::OAuthCallbackInvalid)?
        .to_owned();
    if !matches!(request_parts.next(), Some("HTTP/1.0" | "HTTP/1.1"))
        || request_parts.next().is_some()
    {
        return Err(McpOAuthError::OAuthCallbackInvalid);
    }
    let mut host = None;
    let mut content_length = None;
    let mut transfer_encoding = None;
    for line in lines {
        if line.is_empty() || line.starts_with([' ', '\t']) {
            return Err(McpOAuthError::OAuthCallbackInvalid);
        }
        let (name, value) = line
            .split_once(':')
            .ok_or(McpOAuthError::OAuthCallbackInvalid)?;
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "host" if host.is_none() => host = Some(value.to_owned()),
            "content-length" if content_length.is_none() => content_length = Some(value.to_owned()),
            "transfer-encoding" if transfer_encoding.is_none() => {
                transfer_encoding = Some(value.to_owned())
            }
            _ if matches!(
                name.to_ascii_lowercase().as_str(),
                "host" | "content-length" | "transfer-encoding"
            ) =>
            {
                return Err(McpOAuthError::OAuthCallbackInvalid);
            }
            _ => {}
        }
    }
    Ok(CallbackRequest {
        target: SecretBytes::new(target),
        host: host.ok_or(McpOAuthError::OAuthCallbackInvalid)?,
        content_length,
        transfer_encoding,
    })
}

fn validate_callback_request(
    request: &CallbackRequest,
    callback_path: &str,
    expected_host: &str,
    expected_state: &str,
    expected_issuer: &str,
    require_issuer: bool,
) -> Result<AuthorizationCallback, McpOAuthError> {
    if request.host != expected_host
        || request.transfer_encoding.is_some()
        || request
            .content_length
            .as_deref()
            .is_some_and(|value| value != "0")
    {
        return Err(McpOAuthError::OAuthCallbackInvalid);
    }
    let (path, query) = request
        .target
        .as_str()
        .split_once('?')
        .ok_or(McpOAuthError::OAuthCallbackInvalid)?;
    if path != callback_path || query.is_empty() || request.target.as_str().contains('#') {
        return Err(McpOAuthError::OAuthCallbackInvalid);
    }
    let parameters = parse_query(query)?;
    if parameters
        .get("state")
        .is_none_or(|state| !constant_time_equal(state.as_bytes(), expected_state.as_bytes()))
    {
        return Err(McpOAuthError::OAuthCallbackInvalid);
    }
    if let Some(issuer) = parameters.get("iss") {
        if issuer != expected_issuer {
            return Err(McpOAuthError::OAuthCallbackInvalid);
        }
    } else if require_issuer {
        return Err(McpOAuthError::OAuthCallbackInvalid);
    }
    if parameters.contains_key("error") {
        return Err(McpOAuthError::OAuthAuthorizationFailed);
    }
    let mut parameters = parameters;
    let code = parameters
        .remove("code")
        .ok_or(McpOAuthError::OAuthCallbackInvalid)?;
    if !valid_token(&code) {
        return Err(McpOAuthError::OAuthCallbackInvalid);
    }
    Ok(AuthorizationCallback {
        code: SecretBytes::new(code),
    })
}

fn parse_query(query: &str) -> Result<BTreeMap<String, String>, McpOAuthError> {
    let mut values = BTreeMap::new();
    for pair in query.split('&') {
        let (name, value) = pair
            .split_once('=')
            .ok_or(McpOAuthError::OAuthCallbackInvalid)?;
        if name.is_empty() || values.contains_key(name) {
            return Err(McpOAuthError::OAuthCallbackInvalid);
        }
        let name = percent_decode(name)?;
        let value = percent_decode(value)?;
        if values.insert(name, value).is_some() {
            return Err(McpOAuthError::OAuthCallbackInvalid);
        }
    }
    Ok(values)
}

fn percent_decode(value: &str) -> Result<String, McpOAuthError> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => decoded.push(b' '),
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err(McpOAuthError::OAuthCallbackInvalid);
                }
                let high =
                    hex_nibble(bytes[index + 1]).ok_or(McpOAuthError::OAuthCallbackInvalid)?;
                let low =
                    hex_nibble(bytes[index + 2]).ok_or(McpOAuthError::OAuthCallbackInvalid)?;
                decoded.push((high << 4) | low);
                index += 2;
            }
            byte => decoded.push(byte),
        }
        index += 1;
    }
    String::from_utf8(decoded).map_err(|_| McpOAuthError::OAuthCallbackInvalid)
}

fn hex_nibble(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0
}

fn write_callback_response(stream: &mut TcpStream, success: bool) {
    let (status, message) = if success {
        ("200 OK", "Authorization complete. Return to CodePursuit.")
    } else {
        ("400 Bad Request", "Authorization callback rejected.")
    };
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>CodePursuit authorization</title><p>{message}</p>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let path = std::env::temp_dir().join(format!(
                "codepursuit-mcp-oauth-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).expect("create test root");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                .expect("secure test root");
            Self(path)
        }

        fn store(&self) -> (McpOAuthStore, PathBuf) {
            let workspace = self.0.join("workspace");
            fs::create_dir(&workspace).expect("create workspace");
            fs::set_permissions(&workspace, fs::Permissions::from_mode(0o700))
                .expect("secure workspace");
            let directory = self.0.join("private-state");
            fs::create_dir(&directory).expect("create state directory");
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
                .expect("secure state directory");
            (
                McpOAuthStore::at_directory(&directory, &workspace).expect("open store"),
                workspace,
            )
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn grant(state: GrantState, grant_id: &str) -> StoredGrant {
        StoredGrant {
            server_id: "tickets".to_owned(),
            endpoint: "https://mcp.example.test/mcp".to_owned(),
            resource: "https://mcp.example.test/mcp".to_owned(),
            issuer: "https://auth.example.test/tenant".to_owned(),
            token_endpoint: "https://auth.example.test/token".to_owned(),
            client_id: "public-client-id".to_owned(),
            redirect_uri: "http://127.0.0.1:32100/codepursuit/oauth/path".to_owned(),
            grant_id: grant_id.to_owned(),
            access_token: SecretBytes::new("access-secret-old".to_owned()),
            refresh_token: Some(SecretBytes::new("refresh-secret-old".to_owned())),
            expires_at_unix_ms: None,
            state,
        }
    }

    fn remote_server() -> McpServerConfig {
        McpServerConfig {
            id: "tickets".to_owned(),
            command: None,
            transport: Some("streamable_http".to_owned()),
            url: Some("https://mcp.example.test/mcp".to_owned()),
            credential_env: None,
            egress_expires_at_unix_ms: None,
            protocol_version: None,
            preview_port: None,
            plan_search_tool: None,
        }
    }

    fn egress_deadline() -> u64 {
        now_millis().expect("clock") + 60_000
    }

    #[test]
    fn metadata_candidates_follow_the_fixed_standard_order() {
        let resource_candidates =
            resource_metadata_candidates("https://mcp.example.test/mcp").unwrap();
        assert_eq!(resource_candidates.len(), 2);
        assert_eq!(
            resource_candidates[0].metadata_url,
            "https://mcp.example.test/.well-known/oauth-protected-resource/mcp"
        );
        assert_eq!(
            resource_candidates[0].resource_identity,
            "https://mcp.example.test/mcp"
        );
        assert_eq!(
            resource_candidates[1].metadata_url,
            "https://mcp.example.test/.well-known/oauth-protected-resource"
        );
        assert_eq!(
            resource_candidates[1].resource_identity,
            "https://mcp.example.test/"
        );
        assert_eq!(
            authorization_metadata_candidates("https://auth.example.test/tenant").unwrap(),
            [
                "https://auth.example.test/.well-known/oauth-authorization-server/tenant",
                "https://auth.example.test/.well-known/openid-configuration/tenant",
                "https://auth.example.test/tenant/.well-known/openid-configuration",
            ]
        );
    }

    #[test]
    fn legacy_oauth_probe_matches_the_configured_initialize_profile() {
        let (request, headers) = mcp_oauth_probe_request(McpProtocolVersion::V2025_11_25);
        assert_eq!(
            request,
            json!({
                "jsonrpc": "2.0",
                "id": "codepursuit-oauth-probe",
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {
                        "name": MCP_CLIENT_NAME,
                        "version": MCP_CLIENT_VERSION,
                    },
                },
            })
        );
        assert_eq!(
            headers,
            [
                ("Content-Type", "application/json"),
                ("Accept", "application/json, text/event-stream"),
            ]
        );
    }

    #[test]
    fn root_metadata_candidate_binds_root_resource_and_rejects_other_identity() {
        let candidate =
            resource_metadata_candidates("https://mcp.example.test/mcp").unwrap()[1].clone();
        let metadata = json!({"resource": "https://mcp.example.test/"});
        assert_eq!(
            validate_resource_metadata_identity(&metadata, &candidate.resource_identity).unwrap(),
            "https://mcp.example.test/"
        );
        assert!(matches!(
            validate_resource_metadata_identity(&metadata, "https://mcp.example.test/mcp"),
            Err(McpOAuthError::OAuthMetadataInvalid)
        ));
    }

    #[test]
    fn authorization_prompt_keeps_complete_url_and_requested_scopes() {
        let requested_scope = format!("mcp:{}", "read".repeat(40));
        let context = OAuthContext {
            resource: "https://mcp.example.test/mcp".to_owned(),
            issuer: "https://auth.example.test/tenant".to_owned(),
            authorization_endpoint: "https://auth.example.test/authorize".to_owned(),
            token_endpoint: "https://auth.example.test/token".to_owned(),
            registration_endpoint: "https://auth.example.test/register".to_owned(),
            scope: Some(vec![requested_scope.clone(), "read".to_owned()]),
            authorization_response_iss_parameter_supported: false,
        };
        let state = "state-value-that-is-long-enough-for-a-real-pkce-flow-123";
        let challenge = "pkce-challenge-value-that-is-also-long-enough-456";
        let url = authorization_url(
            &context,
            "public-client-id",
            "http://127.0.0.1:43210/codepursuit/oauth/callback-path",
            state,
            challenge,
        )
        .unwrap();
        assert!(url.len() > 128);

        let mut output = Vec::new();
        write_authorization_prompt(&mut output, "tickets", &context, &url).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains(&format!("Requested scopes: {} read", requested_scope)));
        assert_eq!(output.lines().last(), Some(url.as_str()));
        assert!(output.contains(&format!("state={state}")));
        assert!(output.contains("code_challenge_method=S256"));
        assert!(
            output
                .lines()
                .all(|line| !line.chars().any(char::is_control))
        );
    }

    #[test]
    fn bearer_challenge_collects_parameters_and_rejects_duplicates() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "www-authenticate",
            "Basic realm=legacy, Bearer resource_metadata=\"https://auth.example.test/prm\", scope=\"read write\""
                .parse()
                .unwrap(),
        );
        let challenge = parse_bearer_challenge(&headers).unwrap();
        assert_eq!(
            challenge.resource_metadata.as_deref(),
            Some("https://auth.example.test/prm")
        );
        assert_eq!(
            challenge.scope,
            Some(vec!["read".to_owned(), "write".to_owned()])
        );

        headers.append(
            "www-authenticate",
            "Bearer resource_metadata=\"https://auth.example.test/other\""
                .parse()
                .unwrap(),
        );
        assert!(matches!(
            parse_bearer_challenge(&headers),
            Err(McpOAuthError::OAuthMetadataInvalid)
        ));

        let mut non_bearer = HeaderMap::new();
        non_bearer.insert("www-authenticate", "Basic realm=legacy".parse().unwrap());
        assert!(matches!(
            parse_bearer_challenge(&non_bearer),
            Err(McpOAuthError::OAuthMetadataInvalid)
        ));
    }

    #[test]
    fn absent_authenticate_header_allows_well_known_discovery() {
        let challenge = parse_bearer_challenge(&HeaderMap::new()).unwrap();
        assert!(challenge.resource_metadata.is_none());
        assert!(challenge.scope.is_none());
    }

    #[test]
    fn callback_rejects_duplicate_state_and_requires_advertised_issuer() {
        let request = |target: &str| CallbackRequest {
            target: SecretBytes::new(target.to_owned()),
            host: "127.0.0.1:32100".to_owned(),
            content_length: None,
            transfer_encoding: None,
        };
        assert!(
            validate_callback_request(
                &request("/cb?state=expected&state=expected&code=secret-code"),
                "/cb",
                "127.0.0.1:32100",
                "expected",
                "https://auth.example.test/tenant",
                true,
            )
            .is_err()
        );
        assert!(
            validate_callback_request(
                &request("/cb?state=expected&code=secret-code"),
                "/cb",
                "127.0.0.1:32100",
                "expected",
                "https://auth.example.test/tenant",
                true,
            )
            .is_err()
        );
        let accepted = validate_callback_request(
            &request(
                "/cb?state=expected&iss=https%3A%2F%2Fauth.example.test%2Ftenant&code=secret-code",
            ),
            "/cb",
            "127.0.0.1:32100",
            "expected",
            "https://auth.example.test/tenant",
            true,
        )
        .unwrap();
        assert_eq!(accepted.code.as_str(), "secret-code");
    }

    #[test]
    fn status_does_not_create_store_and_workspace_path_is_refused() {
        let root = TestRoot::new();
        let workspace = root.0.join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::set_permissions(&workspace, fs::Permissions::from_mode(0o700)).unwrap();
        let inside = workspace.join("state");
        assert!(matches!(
            McpOAuthStore::at_directory(&inside, &workspace),
            Err(McpOAuthError::StoreInsideWorkspace)
        ));
        assert!(!inside.exists());

        let absent = root.0.join("not-created").join("state");
        let store = McpOAuthStore::at_directory(&absent, &workspace).unwrap();
        assert_eq!(
            store.status_lines(None, &[remote_server()]).unwrap(),
            ["tickets: not authenticated"]
        );
        assert!(!absent.exists());
    }

    #[test]
    fn unauthenticated_dispatch_does_not_create_or_hold_store_lock() {
        let root = TestRoot::new();
        let workspace = root.0.join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::set_permissions(&workspace, fs::Permissions::from_mode(0o700)).unwrap();
        let directory = root.0.join("not-created");
        let store = McpOAuthStore::at_directory(&directory, &workspace).unwrap();
        let mut lease = store
            .begin_dispatch(
                "tickets",
                "https://mcp.example.test/mcp",
                None,
                egress_deadline(),
                &ProcessCancellation::default(),
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();
        assert!(lease.lock.is_none());
        assert!(lease.credential.is_none());
        assert!(!directory.exists());

        store
            .put_grant(
                grant(GrantState::Active, "login-raced-after-read"),
                &ProcessCancellation::default(),
            )
            .unwrap();
        assert!(lease.take_credential().is_none());
        assert!(lease.lock.is_none());
        assert!(matches!(
            store.begin_dispatch(
                "tickets",
                "https://mcp.example.test/mcp",
                None,
                egress_deadline(),
                &ProcessCancellation::default(),
                Instant::now() + Duration::from_secs(2),
            ),
            Err(McpOAuthError::GrantChanged)
        ));
    }

    #[test]
    fn separate_store_handles_reread_grants_and_reject_stale_executor_ids() {
        let root = TestRoot::new();
        let (store_a, _) = root.store();
        let store_b = store_a.clone();
        store_a
            .put_grant(
                grant(GrantState::Active, "grant-old"),
                &ProcessCancellation::default(),
            )
            .unwrap();
        assert_eq!(
            store_b
                .lookup("tickets", "https://mcp.example.test/mcp")
                .unwrap()
                .unwrap()
                .grant_id,
            "grant-old"
        );
        let lease = store_b
            .begin_dispatch(
                "tickets",
                "https://mcp.example.test/mcp",
                Some("grant-old"),
                egress_deadline(),
                &ProcessCancellation::default(),
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();
        drop(lease);

        store_a
            .remove_server("tickets", &ProcessCancellation::default())
            .unwrap();
        store_a
            .put_grant(
                grant(GrantState::Active, "grant-new"),
                &ProcessCancellation::default(),
            )
            .unwrap();
        assert!(matches!(
            store_b.begin_dispatch(
                "tickets",
                "https://mcp.example.test/mcp",
                Some("grant-old"),
                egress_deadline(),
                &ProcessCancellation::default(),
                Instant::now() + Duration::from_secs(2),
            ),
            Err(McpOAuthError::GrantChanged)
        ));
    }

    #[test]
    fn uncertain_refresh_survives_reopen_and_cannot_be_reused() {
        let root = TestRoot::new();
        let (store, _) = root.store();
        store
            .put_grant(
                grant(GrantState::RefreshUncertain, "grant-uncertain"),
                &ProcessCancellation::default(),
            )
            .unwrap();
        let reopened = store.clone();
        assert_eq!(
            reopened
                .lookup("tickets", "https://mcp.example.test/mcp")
                .unwrap()
                .unwrap()
                .status,
            StoredGrantStatus::RefreshUncertain
        );
        assert!(matches!(
            reopened.begin_dispatch(
                "tickets",
                "https://mcp.example.test/mcp",
                Some("grant-uncertain"),
                egress_deadline(),
                &ProcessCancellation::default(),
                Instant::now() + Duration::from_secs(2),
            ),
            Err(McpOAuthError::RefreshUncertain)
        ));
        let document = reopened.read_document().unwrap().unwrap();
        let grant = &document.grants[0];
        assert_eq!(
            grant.refresh_token.as_ref().unwrap().as_str(),
            "refresh-secret-old"
        );
        assert_eq!(grant.state, GrantState::RefreshUncertain);
    }

    #[test]
    fn rotated_refresh_is_durable_before_dispatch_lease_is_created() {
        let root = TestRoot::new();
        let (store, _) = root.store();
        store
            .put_grant(
                grant(GrantState::RefreshUncertain, "grant-rotated"),
                &ProcessCancellation::default(),
            )
            .unwrap();
        let mut lock = store
            .acquire_lock(
                false,
                &ProcessCancellation::default(),
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();
        persist_rotated_refresh(
            &mut lock,
            0,
            "grant-rotated",
            "refresh-secret-old",
            TokenResponse {
                access_token: SecretBytes::new("access-secret-new".to_owned()),
                refresh_token: Some(SecretBytes::new("refresh-secret-new".to_owned())),
                expires_at_unix_ms: Some(egress_deadline()),
            },
        )
        .unwrap();
        drop(lock);

        let lease = store
            .begin_dispatch(
                "tickets",
                "https://mcp.example.test/mcp",
                Some("grant-rotated"),
                egress_deadline(),
                &ProcessCancellation::default(),
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();
        drop(lease);
        let document = store.read_document().unwrap().unwrap();
        assert_eq!(
            document.grants[0].access_token.as_str(),
            "access-secret-new"
        );
        assert_eq!(
            document.grants[0].refresh_token.as_ref().unwrap().as_str(),
            "refresh-secret-new"
        );
        assert_eq!(document.grants[0].state, GrantState::Active);
    }

    #[test]
    fn refresh_response_must_rotate_token_and_errors_do_not_echo_response_body() {
        let root = TestRoot::new();
        let (store, _) = root.store();
        store
            .put_grant(
                grant(GrantState::RefreshUncertain, "grant-uncertain"),
                &ProcessCancellation::default(),
            )
            .unwrap();
        let mut lock = store
            .acquire_lock(
                false,
                &ProcessCancellation::default(),
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap();
        assert!(matches!(
            persist_rotated_refresh(
                &mut lock,
                0,
                "grant-uncertain",
                "refresh-secret-old",
                TokenResponse {
                    access_token: SecretBytes::new("access-secret-new".to_owned()),
                    refresh_token: Some(SecretBytes::new("refresh-secret-old".to_owned())),
                    expires_at_unix_ms: Some(egress_deadline()),
                },
            ),
            Err(McpOAuthError::OAuthTokenInvalid)
        ));
        drop(lock);
        assert_eq!(
            store.read_document().unwrap().unwrap().grants[0].state,
            GrantState::RefreshUncertain
        );

        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let response = OAuthHttpResponse {
            status: 400,
            headers,
            body: SecretBuffer(b"refresh-secret-old provider-detail".to_vec()),
        };
        let error = parse_token_response(Ok(response)).err().unwrap();
        let message = error.to_string();
        assert!(!message.contains("refresh-secret-old"));
        assert!(!message.contains("provider-detail"));
    }
}
