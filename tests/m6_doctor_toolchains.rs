use codepursuit::{DoctorReport, DoctorStatus, ProductConfig};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-doctor-toolchains-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn doctor_config(
    database_path: &Path,
    workspace_root: &Path,
    node_root: &Path,
    workspace_id: &str,
) -> ProductConfig {
    doctor_config_with_egress(
        database_path,
        workspace_root,
        node_root,
        workspace_id,
        u64::MAX,
    )
}

fn doctor_config_with_egress(
    database_path: &Path,
    workspace_root: &Path,
    node_root: &Path,
    workspace_id: &str,
    expires_at_unix_ms: u64,
) -> ProductConfig {
    let document = json!({
        "schema_version": 2,
        "database_path": database_path,
        "workspace_root": workspace_root,
        "session_id": format!("doctor-{workspace_id}-session"),
        "workspace_id": workspace_id,
        "provider": {
            "kind": "openai",
            "origin": "https://provider.invalid",
            "base_path": "/v1",
            "destination_fingerprint": "doctor-toolchains-destination-v1",
            "account_profile": "doctor-toolchains-profile",
            "api_revision": "2026-08-24",
            "model": "doctor-toolchains-model",
            "transport_options_fingerprint": "doctor-toolchains-transport-v1",
            "credential_env": "CODEPURSUIT_DOCTOR_TOOLCHAINS_CREDENTIAL_MUST_NOT_EXIST"
        },
        "builtin_policy": "read_only",
        "approval_policy": "deny",
        "instruction_policy": "disabled",
        "process_toolchains": { "node": node_root },
        "egress": { "expires_at_unix_ms": expires_at_unix_ms }
    });
    ProductConfig::from_json(&document.to_string()).unwrap()
}

#[test]
fn doctor_reports_expired_provider_egress_before_any_request() {
    let directory = TestDirectory::new("expired-egress");
    let workspace = directory.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let node_root = directory.path().join("node-toolchain");
    fs::create_dir_all(node_root.join("bin")).unwrap();
    let database = directory.path().join("expired-egress.db");
    let config = doctor_config_with_egress(
        &database,
        &workspace,
        &node_root,
        "doctor-expired-egress",
        1,
    );

    let report = DoctorReport::run(&config);
    let egress = check(&report, "provider.egress");
    assert_eq!(egress.status(), DoctorStatus::Fail, "{}", egress.message());
    assert!(egress.message().contains("expired"));
    assert!(egress.message().contains("egress.expires_at_unix_ms"));
}

#[test]
fn doctor_marks_loopback_credentials_not_required_without_claiming_provider_readiness() {
    let directory = TestDirectory::new("loopback-credential");
    let workspace = directory.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let config = ProductConfig::from_json(
        &json!({
            "schema_version": 2,
            "database_path": directory.path().join("loopback.db"),
            "workspace_root": workspace,
            "session_id": "doctor-loopback-session",
            "workspace_id": "doctor-loopback-workspace",
            "provider": {
                "kind": "custom",
                "api_surface": "chat_completions",
                "origin": "http://127.0.0.1:11434",
                "base_path": "/v1",
                "destination_fingerprint": "doctor-loopback-destination-v1",
                "account_profile": null,
                "api_revision": "fixture",
                "model": "doctor-loopback-model",
                "transport_options_fingerprint": "doctor-loopback-transport-v1"
            },
            "builtin_policy": "read_only",
            "approval_policy": "deny",
            "instruction_policy": "disabled",
            "egress": { "expires_at_unix_ms": u64::MAX }
        })
        .to_string(),
    )
    .unwrap();

    let report = DoctorReport::run(&config);
    let credential = check(&report, "provider.credential");
    assert_eq!(credential.status(), DoctorStatus::Pass);
    assert!(credential.message().contains("not required"));
    assert!(
        credential
            .message()
            .contains("readiness has not been tested")
    );
    assert!(!credential.message().contains("ready"));

    let capability = check(&report, "provider.capability");
    assert_eq!(capability.status(), DoctorStatus::Warning);
    assert!(capability.message().contains("unknown"));
}

fn directory_entries(path: &Path) -> Vec<String> {
    let mut entries = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    entries.sort();
    entries
}

fn check<'a>(report: &'a DoctorReport, code: &str) -> &'a codepursuit::DoctorCheck {
    report
        .checks()
        .iter()
        .find(|check| check.code() == code)
        .unwrap_or_else(|| panic!("doctor report omitted {code}"))
}

#[test]
fn doctor_probes_configured_node_in_strong_read_only_workspace() {
    let directory = TestDirectory::new("configured-and-missing");
    let workspace = directory.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let sentinel = workspace.join("sentinel");
    fs::write(&sentinel, b"workspace must remain unchanged").unwrap();

    let node_root = directory.path().join("node-toolchain");
    fs::create_dir_all(node_root.join("bin")).unwrap();
    let node = node_root.join("bin/node");
    fs::write(
        &node,
        b"#!/bin/sh\nprintf '%s\\n' 'v0.0.0-codepursuit-test'\n",
    )
    .unwrap();
    fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();

    let database = directory.path().join("configured.db");
    let configured = doctor_config(
        &database,
        &workspace,
        &node_root,
        "doctor-configured-workspace",
    );
    let entries_before = directory_entries(&workspace);
    let sentinel_before = fs::read(&sentinel).unwrap();
    let report = DoctorReport::run(&configured);
    let strong = check(&report, "sandbox.strong");
    if strong.status() == DoctorStatus::Fail
        && strong.message().contains("Strong Sandbox is unavailable")
        && std::env::var_os("CODEPURSUIT_REQUIRE_STRONG_SANDBOX").is_none()
    {
        eprintln!("SKIP: outer host does not permit doctor Strong probes");
        return;
    }
    assert_eq!(strong.status(), DoctorStatus::Pass, "{}", strong.message());

    let node_check = check(&report, "process.toolchain.node");
    assert_eq!(
        node_check.status(),
        DoctorStatus::Pass,
        "{}",
        node_check.message()
    );
    assert!(node_check.message().contains("command startup only"));
    assert!(node_check.message().contains("not dependencies or builds"));
    assert_eq!(directory_entries(&workspace), entries_before);
    assert_eq!(fs::read(&sentinel).unwrap(), sentinel_before);
    assert!(!database.exists());

    let missing_directory = TestDirectory::new("missing-node");
    let missing_workspace = missing_directory.path().join("workspace");
    fs::create_dir(&missing_workspace).unwrap();
    let missing_sentinel = missing_workspace.join("sentinel");
    fs::write(&missing_sentinel, b"workspace must remain unchanged").unwrap();
    let missing_node_root = missing_directory.path().join("node-toolchain");
    fs::create_dir_all(missing_node_root.join("bin")).unwrap();
    let missing_database = missing_directory.path().join("missing.db");
    let missing = doctor_config(
        &missing_database,
        &missing_workspace,
        &missing_node_root,
        "doctor-missing-workspace",
    );
    let missing_entries_before = directory_entries(&missing_workspace);
    let missing_sentinel_before = fs::read(&missing_sentinel).unwrap();
    let missing_report = DoctorReport::run(&missing);
    let missing_node = check(&missing_report, "process.toolchain.node");
    assert_eq!(missing_node.status(), DoctorStatus::Fail);
    assert!(missing_node.message().contains("node --version"));
    assert!(
        missing_node.message().contains("code") || missing_node.message().contains("probe failed")
    );
    assert_eq!(
        directory_entries(&missing_workspace),
        missing_entries_before
    );
    assert_eq!(
        fs::read(&missing_sentinel).unwrap(),
        missing_sentinel_before
    );
    assert!(!missing_database.exists());
}

#[test]
fn doctor_reports_configured_strong_and_host_process_environments() {
    let directory = TestDirectory::new("full-process-environments");
    let workspace = directory.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let sentinel = workspace.join("sentinel");
    fs::write(&sentinel, b"workspace must remain unchanged").unwrap();

    let node_root = directory.path().join("node-toolchain");
    fs::create_dir_all(node_root.join("bin")).unwrap();
    let node = node_root.join("bin/node");
    fs::write(
        &node,
        b"#!/bin/sh\n[ \"$1\" = \"--version\" ] || exit 2\n[ -r /workspace/sentinel ] || exit 3\nif ( : > /workspace/doctor-must-not-create ) 2>/dev/null; then exit 4; fi\nprintf '%s\\n' 'v0.0.0-codepursuit-test'\n",
    )
    .unwrap();
    fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();
    let registry = directory.path().join("cargo-registry");
    fs::create_dir(&registry).unwrap();
    let database = directory.path().join("full-process-environments.db");

    let config = ProductConfig::from_json(
        &json!({
            "schema_version": 2,
            "database_path": database,
            "workspace_root": workspace,
            "session_id": "doctor-full-environments-session",
            "workspace_id": "doctor-full-environments-workspace",
            "provider": {
                "kind": "custom",
                "api_surface": "chat_completions",
                "origin": "http://127.0.0.1:11434",
                "base_path": "/v1",
                "destination_fingerprint": "doctor-environments-destination-v1",
                "account_profile": null,
                "api_revision": "fixture",
                "model": "doctor-environments-model",
                "transport_options_fingerprint": "doctor-environments-transport-v1"
            },
            "builtin_policy": "coding",
            "approval_policy": "full",
            "instruction_policy": "disabled",
            "process_toolchains": { "node": node_root, "cargo_registry": registry },
            "egress": { "expires_at_unix_ms": u64::MAX }
        })
        .to_string(),
    )
    .unwrap();
    let disclosure = config.invocation_disclosure();
    assert_eq!(disclosure.approval_policy, "full");
    assert_eq!(disclosure.sandbox.selected_policy, "full_host_guarded");

    let entries_before = directory_entries(&workspace);
    let sentinel_before = fs::read(&sentinel).unwrap();
    let report = DoctorReport::run(&config);
    assert_eq!(serde_json::to_value(&report).unwrap()["schema_version"], 1);
    let workspace_check = check(&report, "workspace.open");
    assert_eq!(
        workspace_check.status(),
        DoctorStatus::Pass,
        "{}",
        workspace_check.message()
    );
    let sandbox_check = check(&report, "sandbox.strong");
    assert_eq!(
        sandbox_check.status(),
        DoctorStatus::Pass,
        "{}",
        sandbox_check.message()
    );
    let node_check = check(&report, "process.toolchain.node");
    assert_eq!(
        node_check.status(),
        DoctorStatus::Pass,
        "{}",
        node_check.message()
    );
    assert!(node_check.message().contains("command startup only"));
    assert!(node_check.message().contains("not dependencies or builds"));
    assert_eq!(directory_entries(&workspace), entries_before);
    assert_eq!(fs::read(&sentinel).unwrap(), sentinel_before);
    assert!(!database.exists());

    let missing = ["process.environment.strong", "process.environment.host"]
        .into_iter()
        .filter(|code| !report.checks().iter().any(|check| check.code() == *code))
        .collect::<Vec<_>>();
    assert!(
        missing.is_empty(),
        "doctor report omitted checks: {missing:?}"
    );

    let strong = check(&report, "process.environment.strong");
    let host = check(&report, "process.environment.host");
    assert_eq!(strong.status(), DoctorStatus::Pass, "{}", strong.message());
    assert_eq!(host.status(), DoctorStatus::Pass, "{}", host.message());

    for expected in [
        "network=denied".to_owned(),
        "cwd=/workspace".to_owned(),
        "PATH=/toolchains/node/bin:/usr/local/bin:/usr/bin:/bin".to_owned(),
        "HOME=/tmp/codepursuit-home".to_owned(),
        "CARGO_HOME=/tmp/codepursuit-cargo-home".to_owned(),
        "CARGO_NET_OFFLINE=true".to_owned(),
        format!(
            "toolchain:node:{}:read-only:/toolchains/node",
            node_root.display()
        ),
        format!(
            "toolchain:cargo-registry:{}:read-only:/tmp/codepursuit-cargo-home/registry",
            registry.display()
        ),
    ] {
        assert!(strong.message().contains(&expected), "{}", strong.message());
    }
    assert!(!strong.message().contains("LD_LIBRARY_PATH="));

    for expected in [
        "network=host".to_owned(),
        format!("cwd={}", workspace.display()),
        format!(
            "PATH={}:/usr/local/bin:/usr/bin:/bin",
            node_root.join("bin").display()
        ),
        "HOME=/tmp/codepursuit-home".to_owned(),
        format!("toolchain:node:{}:host-path", node_root.display()),
    ] {
        assert!(host.message().contains(&expected), "{}", host.message());
    }
    assert!(!host.message().contains("CARGO_HOME="));
    assert!(!host.message().contains("CARGO_NET_OFFLINE="));
    assert!(!host.message().contains("LD_LIBRARY_PATH="));

    let host_explanation = host.message().to_ascii_lowercase();
    for expected in ["default", "full_host_guarded", "registry", "strong", "only"] {
        assert!(host_explanation.contains(expected), "{}", host.message());
    }
    let explanation = format!("{} {}", strong.message(), host.message()).to_ascii_lowercase();
    for expected in [
        "config",
        "default",
        "scope",
        "override",
        "not the current session",
    ] {
        assert!(explanation.contains(expected), "{explanation}");
    }
}
