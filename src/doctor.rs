use crate::{
    BUILTIN_TOOL_SCHEMA_VERSION, BuiltinToolError, BuiltinToolExecutor, BuiltinToolPlanner,
    PROCESS_RUN_OPERATION, ProductConfig, ResumeBindingStatus,
};
use codepursuit_core::IntentDigest;
use codepursuit_platform::{
    ManagedWorkspace, ProcessCancellation, ProcessExecutionError, ProcessFilesystemScope,
    ProcessIntent, ProcessNetworkPolicy, ProcessSandboxLevel, ProcessStdin, ProcessTermination,
};
use codepursuit_protocol::{EffectOutcome, ModelAttemptId, ToolCallId};
use codepursuit_storage::{DATABASE_SCHEMA_VERSION, SqliteRuntimeJournal};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DOCTOR_REPORT_V1: u16 = 1;
const TOOLCHAIN_PROBE_CAPTURE_LIMIT_BYTES: usize = 8 * 1024;
const TOOLCHAIN_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorStatus {
    Pass,
    Warning,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorCheck {
    code: &'static str,
    status: DoctorStatus,
    message: String,
}

impl DoctorCheck {
    fn new(code: &'static str, status: DoctorStatus, message: impl Into<String>) -> Self {
        Self {
            code,
            status,
            message: message.into(),
        }
    }

    pub fn code(&self) -> &'static str {
        self.code
    }

    pub fn status(&self) -> DoctorStatus {
        self.status
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    schema_version: u16,
    codepursuit_version: &'static str,
    target_os: &'static str,
    target_arch: &'static str,
    product_config_schema_version: u16,
    database_schema_version: u32,
    checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn run(config: &ProductConfig) -> Self {
        let mut checks = Vec::new();
        checks.push(DoctorCheck::new(
            "platform.linux",
            if cfg!(target_os = "linux") {
                DoctorStatus::Pass
            } else {
                DoctorStatus::Fail
            },
            if cfg!(target_os = "linux") {
                "Linux/WSL platform detected"
            } else {
                "Public Beta requires Linux or WSL"
            },
        ));
        let disclosure = config.invocation_disclosure();
        checks.push(DoctorCheck::new(
            "provider.endpoint",
            DoctorStatus::Pass,
            format!(
                "{} ({}) · Direct connection only. No proxy or redirects. If a proxy is required, stay offline with `codepursuit inspect --config CONFIG SESSION_ID`.",
                disclosure.provider.origin, disclosure.provider.destination_fingerprint
            ),
        ));
        checks.push(provider_egress_check(config, &disclosure));
        checks.extend(mcp_access_checks(config));

        let workspace = match config.open_process_workspace() {
            Ok(workspace) => {
                checks.push(DoctorCheck::new(
                    "workspace.open",
                    DoctorStatus::Pass,
                    "Workspace root and configured process toolchain directories opened",
                ));
                Some(workspace)
            }
            Err(error) => {
                checks.push(DoctorCheck::new(
                    "workspace.open",
                    DoctorStatus::Fail,
                    format!("Workspace or configured process toolchain cannot be opened: {error}"),
                ));
                None
            }
        };

        if config.database_path().exists() {
            match SqliteRuntimeJournal::open_read_only(
                config.database_path(),
                config.session_id().clone(),
            ) {
                Ok(_) => checks.push(DoctorCheck::new(
                    "session.open",
                    DoctorStatus::Pass,
                    "Configured durable Session opens read-only",
                )),
                Err(error) => checks.push(DoctorCheck::new(
                    "session.open",
                    DoctorStatus::Fail,
                    format!("Configured durable Session cannot be opened: {error}"),
                )),
            }
            match config.resume_preflight(config.session_id()) {
                Ok(preflight) => {
                    checks.push(binding_check(
                        "session.provider_target",
                        preflight.provider_target(),
                    ));
                    checks.push(binding_check(
                        "session.configuration",
                        preflight.configuration(),
                    ));
                    checks.push(binding_check(
                        "session.workspace_root",
                        preflight.workspace_root(),
                    ));
                }
                Err(error) => checks.push(DoctorCheck::new(
                    "session.preflight",
                    DoctorStatus::Fail,
                    format!("Session preflight failed: {error}"),
                )),
            }
        } else {
            checks.push(DoctorCheck::new(
                "session.open",
                DoctorStatus::Warning,
                "Database does not exist yet; `codepursuit run` will create the configured Session",
            ));
        }

        let variable = config.credential_env().unwrap_or_default();
        let (status, message) = match disclosure.credential.presence {
            "not_required" => (
                DoctorStatus::Pass,
                "Provider credential is not required for this loopback HTTP target. Service readiness has not been tested.".to_owned(),
            ),
            "present" => (
                DoctorStatus::Pass,
                format!("Credential source {variable} is present. The service has not verified it."),
            ),
            "invalid" => (
                DoctorStatus::Fail,
                format!("Credential source {variable} is invalid. Set a nonempty value of up to 4096 visible ASCII characters without spaces and restart CodePursuit."),
            ),
            _ => (
                DoctorStatus::Fail,
                format!("Credential source {variable} is not set. Supply it privately, export {variable} in this shell and run doctor again."),
            ),
        };
        checks.push(DoctorCheck::new("provider.credential", status, message));
        checks.push(DoctorCheck::new(
            "provider.capability",
            DoctorStatus::Warning,
            "Configured model capability evidence is unknown until a live contract probe runs",
        ));

        match workspace {
            Some(workspace) => {
                checks.extend(process_environment_checks(
                    config,
                    &workspace,
                    disclosure.sandbox.selected_policy,
                ));
                checks.extend(toolchain_probe_checks(config, &workspace));
                checks.push(strong_sandbox_check(&workspace));
            }
            None => checks.push(DoctorCheck::new(
                "sandbox.strong",
                DoctorStatus::Fail,
                "Strong Sandbox cannot be probed without the configured Workspace",
            )),
        }

        Self {
            schema_version: DOCTOR_REPORT_V1,
            codepursuit_version: env!("CARGO_PKG_VERSION"),
            target_os: std::env::consts::OS,
            target_arch: std::env::consts::ARCH,
            product_config_schema_version: crate::PRODUCT_CONFIG_V2,
            database_schema_version: DATABASE_SCHEMA_VERSION,
            checks,
        }
    }

    pub fn checks(&self) -> &[DoctorCheck] {
        &self.checks
    }

    pub fn ready(&self) -> bool {
        self.checks
            .iter()
            .all(|check| check.status != DoctorStatus::Fail)
    }
}

fn provider_egress_check(
    config: &ProductConfig,
    disclosure: &crate::InvocationDisclosure,
) -> DoctorCheck {
    let deadline = crate::view::retry_time_utc(disclosure.provider_egress.expires_at_unix_ms);
    match config.check_provider_egress() {
        Ok(()) => {
            let references = if disclosure.workspace.reference_directories.is_empty() {
                ""
            } else {
                " and configured reference files"
            };
            DoctorCheck::new(
                "provider.egress",
                DoctorStatus::Pass,
                format!(
                    "Permission expires {deadline}. Requests may include conversation history, attachments, selected lines, command output and workspace files{references}."
                ),
            )
        }
        Err(crate::ProductError::EgressExpired { .. }) => DoctorCheck::new(
            "provider.egress",
            DoctorStatus::Fail,
            format!(
                "Permission expired {deadline}. To renew, run `codepursuit config set --config CONFIG egress.expires_at_unix_ms <future-unix-ms>` and reopen the Session."
            ),
        ),
        Err(error) => DoctorCheck::new("provider.egress", DoctorStatus::Fail, error.to_string()),
    }
}

fn mcp_access_checks(config: &ProductConfig) -> impl Iterator<Item = DoctorCheck> + '_ {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    config.mcp_servers().iter().map(move |server| {
        let id = &server.id;
        if let (Some(url), Some(expiry)) = (&server.url, server.egress_expires_at_unix_ms) {
            let endpoint = codepursuit_extensions::McpServerIdentity::canonical_http_endpoint(url)
                .expect("validated remote MCP endpoint");
            let uri: ureq::http::Uri = endpoint.parse().expect("canonical MCP URL");
            let digest = format!("{:x}", Sha256::digest(endpoint.as_bytes()));
            let authority = uri.authority().expect("validated MCP authority");
            let deadline = crate::view::retry_time_utc(expiry);
            // An unavailable MCP service leaves the built-in tools usable.
            let (status, detail) = match &now {
                Ok(time) if time.as_millis() < u128::from(expiry) => (
                    DoctorStatus::Pass, format!("Permission expires {deadline}. Service access untested."),
                ),
                Ok(_) => (
                    DoctorStatus::Warning, format!("Permission expired {deadline}. To use this server, renew its egress_expires_at_unix_ms and run /mcp reload."),
                ),
                Err(_) => (DoctorStatus::Warning, "Check the system clock before using this server.".to_owned()),
            };
            return DoctorCheck::new("mcp.egress", status, format!("{id} · https://{authority} (endpoint-{}) · {detail} When authorized, receives discovery requests and tool arguments.", &digest[..16]));
        }
        let scope = match server.preview_port {
            Some(port) => format!("Managed preview at 127.0.0.1:{port} inside the sandbox"),
            None => "Network disabled".to_owned(),
        };
        DoctorCheck::new("mcp.stdio", DoctorStatus::Pass, format!("{id} · Read-only workspace · {scope}"))
    })
}

pub fn observe_strong_sandbox(config: &ProductConfig) -> &'static str {
    match config.open_process_workspace() {
        Ok(workspace) if strong_sandbox_check(&workspace).status() == DoctorStatus::Pass => {
            "strong"
        }
        Ok(_) | Err(_) => "unavailable_or_probe_failed",
    }
}

fn binding_check(code: &'static str, status: ResumeBindingStatus) -> DoctorCheck {
    match status {
        ResumeBindingStatus::Matched => {
            DoctorCheck::new(code, DoctorStatus::Pass, "Durable binding matches")
        }
        ResumeBindingStatus::Changed if code == "session.provider_target" => DoctorCheck::new(
            code,
            DoctorStatus::Fail,
            "The saved Session uses another Provider connection. Restore its original connection or start a separate Session with `codepursuit new --config CONFIG`.",
        ),
        ResumeBindingStatus::Changed => {
            DoctorCheck::new(code, DoctorStatus::Fail, "Durable binding changed")
        }
        ResumeBindingStatus::Missing => {
            DoctorCheck::new(code, DoctorStatus::Fail, "Durable binding is missing")
        }
    }
}

fn process_environment_checks(
    config: &ProductConfig,
    workspace: &ManagedWorkspace,
    default_policy: &str,
) -> [DoctorCheck; 2] {
    [
        DoctorCheck::new(
            "process.environment.strong",
            DoctorStatus::Pass,
            process_environment_message(
                "Strong Workspace (network=denied)",
                "/workspace",
                workspace.process_environment(),
                workspace.process_toolchain_resources(ProcessSandboxLevel::Strong),
                default_policy,
            ),
        ),
        DoctorCheck::new(
            "process.environment.host",
            DoctorStatus::Pass,
            process_environment_message(
                "Host Guarded (network=host)",
                &workspace.root_path().display().to_string(),
                config.full_process_environment(),
                workspace.process_toolchain_resources(ProcessSandboxLevel::Guarded),
                default_policy,
            ),
        ),
    ]
}

fn process_environment_message(
    scope: &str,
    cwd: &str,
    environment: BTreeMap<String, String>,
    resources: Vec<String>,
    default_policy: &str,
) -> String {
    let values = [
        "PATH",
        "HOME",
        "CARGO_HOME",
        "CARGO_NET_OFFLINE",
        "LD_LIBRARY_PATH",
    ]
    .into_iter()
    .map(|name| match environment.get(name) {
        Some(value) => format!("{name}={value}"),
        None => format!("{name} not set"),
    })
    .collect::<Vec<_>>()
    .join("; ");
    format!(
        "{scope} process environment when selected; configured default scope policy={default_policy}. \
         This describes configuration, not the current Session; commands can override scope and cwd \
         subject to their permissions. Root cwd={cwd}; {values}; toolchain resources=[{}]. \
         The environment is constructed without inheriting the starting shell. A configured Cargo registry \
         is mounted only for Strong; Host uses the host filesystem.",
        resources.join(", ")
    )
}

fn toolchain_probe_checks(
    config: &ProductConfig,
    workspace: &ManagedWorkspace,
) -> Vec<DoctorCheck> {
    config
        .process_toolchain_probes()
        .into_iter()
        .map(|(name, guest_path)| toolchain_probe_check(workspace, name, guest_path))
        .collect()
}

fn toolchain_probe_check(
    workspace: &ManagedWorkspace,
    name: &'static str,
    guest_path: &'static str,
) -> DoctorCheck {
    let code = match name {
        "rustc" => "process.toolchain.rustc",
        "cargo" => "process.toolchain.cargo",
        "node" => "process.toolchain.node",
        _ => unreachable!("ProductConfig exposes only fixed process toolchain probes"),
    };
    let intent = ProcessIntent {
        intent_digest: IntentDigest::new(format!("sha256:doctor-toolchain-{name}-version"))
            .expect("fixed toolchain probe digest is non-empty"),
        argv: vec![guest_path.to_owned(), "--version".to_owned()],
        cwd: None,
        environment: workspace.process_environment(),
        stdin: ProcessStdin::Null,
        capture_limit_bytes: TOOLCHAIN_PROBE_CAPTURE_LIMIT_BYTES,
        timeout: TOOLCHAIN_PROBE_TIMEOUT,
        requested_network: ProcessNetworkPolicy::Denied,
        requested_filesystem: ProcessFilesystemScope::WorkspaceReadOnly,
    };
    let result = workspace.execute_process(
        &intent,
        ProcessSandboxLevel::Strong,
        &ProcessCancellation::default(),
        |_| {},
    );
    match result {
        Ok(output) => match output.termination() {
            ProcessTermination::Exited { code: Some(0) } => DoctorCheck::new(
                code,
                DoctorStatus::Pass,
                format!(
                    "{name} --version launched successfully; this proves command startup only, not dependencies or builds"
                ),
            ),
            ProcessTermination::Exited { code: exit_code } => DoctorCheck::new(
                code,
                DoctorStatus::Fail,
                format!(
                    "{name} --version exited unsuccessfully with code {exit_code:?}: {}",
                    process_probe_output(&output)
                ),
            ),
            ProcessTermination::TimedOut => DoctorCheck::new(
                code,
                DoctorStatus::Fail,
                format!(
                    "{name} --version timed out after {} ms",
                    TOOLCHAIN_PROBE_TIMEOUT.as_millis()
                ),
            ),
            ProcessTermination::Cancelled => DoctorCheck::new(
                code,
                DoctorStatus::Fail,
                format!("{name} --version was cancelled before completion"),
            ),
        },
        Err(error) => DoctorCheck::new(
            code,
            DoctorStatus::Fail,
            format!("{name} --version probe failed in Strong Sandbox: {error}"),
        ),
    }
}

fn process_probe_output(output: &codepursuit_platform::ProcessOutput) -> String {
    let bytes = if output.stderr().bytes().is_empty() {
        output.stdout().bytes()
    } else {
        output.stderr().bytes()
    };
    let text = String::from_utf8_lossy(bytes);
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        "no diagnostic output".to_owned()
    } else {
        text.chars().take(256).collect()
    }
}

fn strong_sandbox_check(workspace: &ManagedWorkspace) -> DoctorCheck {
    let planner = BuiltinToolPlanner::new(workspace);
    let intent = planner.plan_intent(
        &ModelAttemptId::new("doctor-strong-attempt").expect("static ID is non-empty"),
        ToolCallId::new("doctor-strong-call").expect("static ID is non-empty"),
        PROCESS_RUN_OPERATION,
        &format!(
            r#"{{"schema_version":{BUILTIN_TOOL_SCHEMA_VERSION},"argv":["/bin/true"],"cwd":null,"timeout_ms":2000}}"#
        ),
    );
    let result =
        intent.and_then(|intent| BuiltinToolExecutor::new(workspace).execute_intent(&intent));
    match result {
        Ok(execution) if execution.outcome() == EffectOutcome::Applied => DoctorCheck::new(
            "sandbox.strong",
            DoctorStatus::Pass,
            "Strong Sandbox completed a harmless process probe",
        ),
        Err(BuiltinToolError::Process(ProcessExecutionError::StrongSandboxUnavailable)) => {
            DoctorCheck::new(
                "sandbox.strong",
                DoctorStatus::Fail,
                "Strong Sandbox is unavailable on this host. Check /usr/bin/bwrap and support for Linux namespaces and mounts in this environment, then run doctor again.",
            )
        }
        Ok(_) => DoctorCheck::new(
            "sandbox.strong",
            DoctorStatus::Fail,
            "Strong Sandbox probe did not complete successfully",
        ),
        Err(error) => DoctorCheck::new(
            "sandbox.strong",
            DoctorStatus::Fail,
            format!("Strong Sandbox probe failed: {error}"),
        ),
    }
}
