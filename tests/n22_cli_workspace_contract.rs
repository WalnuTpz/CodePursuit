use codepursuit_core::{
    ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind, ProviderModelIdentity,
    ProviderTargetV1, ProviderTransportOptionsFingerprint,
};
use codepursuit_platform::ManagedWorkspace;
use codepursuit_protocol::{SessionId, WorkspaceId};
use codepursuit_storage::{SessionDescriptor, SqliteRuntimeJournal};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const PRIMARY_ID: &str = "n22-primary-workspace";
const LINKED_ID: &str = "n22-linked-workspace";
const SESSION_ID: &str = "n22-cli-workspace-session";

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-n22-cli-workspace-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn git(root: &Path, arguments: &[&str]) -> String {
    let output = Command::new("/usr/bin/git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "--literal-pathspecs",
            "-c",
            "user.name=CodePursuit Tests",
            "-c",
            "user.email=tests@localhost",
        ])
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn changes(config: &Path, arguments: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
    command
        .args(["changes", "--config"])
        .arg(config)
        .args(arguments);
    command.output().unwrap()
}

fn configuration(directory: &TestDirectory, primary: &Path, linked: &Path) -> PathBuf {
    let config_path = directory.path().join("config.json");
    let config = json!({
        "schema_version": 2,
        "database_path": directory.path().join("runtime.db"),
        "workspace_root": primary,
        "session_id": SESSION_ID,
        "workspace_id": PRIMARY_ID,
        "linked_workspace": {
            "workspace_id": LINKED_ID,
            "root": linked,
        },
        "provider": {
            "kind": "openai",
            "origin": "https://provider.invalid",
            "base_path": "/v1",
            "destination_fingerprint": "n22-cli-destination-v1",
            "account_profile": "n22-cli-profile",
            "api_revision": "2026-08-24",
            "model": "n22-cli-model",
            "transport_options_fingerprint": "n22-cli-transport-v1",
            "credential_env": "CODEPURSUIT_N22_CLI_CREDENTIAL_MUST_NOT_BE_READ"
        },
        "builtin_policy": "read_only",
        "approval_policy": "deny",
        "instruction_policy": "disabled",
        "egress": { "expires_at_unix_ms": u64::MAX }
    });
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    config_path
}

fn bind_session_roots(directory: &TestDirectory, primary: &Path, linked: &Path) {
    let session_id = SessionId::new(SESSION_ID).unwrap();
    let database_path = directory.path().join("runtime.db");
    let mut journal = SqliteRuntimeJournal::create(&database_path, session_id).unwrap();
    let descriptor = SessionDescriptor::new(
        ProviderTargetV1::new(
            ProviderKind::new("openai").unwrap(),
            ProviderEndpointV1::new("https://provider.invalid", "/v1", "n22-cli-destination-v1")
                .unwrap(),
            codepursuit_core::AccountProfileIdentity::profile("n22-cli-profile").unwrap(),
            ProviderApiSurfaceV1::new("responses", "2026-08-24").unwrap(),
            ProviderModelIdentity::new("n22-cli-model").unwrap(),
            ProviderTransportOptionsFingerprint::new("n22-cli-transport-v1").unwrap(),
        ),
        r#"{"schema_version":1}"#,
    )
    .unwrap();
    journal.bind_session_descriptor(&descriptor).unwrap();
    let primary_workspace =
        ManagedWorkspace::open(primary, WorkspaceId::new(PRIMARY_ID).unwrap()).unwrap();
    let linked_workspace =
        ManagedWorkspace::open(linked, WorkspaceId::new(LINKED_ID).unwrap()).unwrap();
    journal
        .bind_workspace_root(primary_workspace.binding())
        .unwrap();
    journal
        .bind_workspace_root(linked_workspace.binding())
        .unwrap();
}

#[test]
fn changes_selects_each_repository_and_reports_its_identity_for_same_path() {
    let directory = TestDirectory::new();
    let primary = directory.path().join("primary");
    let linked = directory.path().join("linked");
    std::fs::create_dir(&primary).unwrap();
    std::fs::create_dir(&linked).unwrap();
    for (root, replacement) in [(&primary, "primary edit"), (&linked, "linked edit")] {
        git(root, &["init", "--quiet"]);
        std::fs::write(root.join("same.txt"), "base\n").unwrap();
        git(root, &["add", "same.txt"]);
        git(root, &["commit", "--quiet", "-m", "fixture base"]);
        std::fs::write(root.join("same.txt"), format!("{replacement}\n")).unwrap();
    }
    bind_session_roots(&directory, &primary, &linked);
    let config = configuration(&directory, &primary, &linked);

    let default_root = changes(&config, &["--path", "same.txt", "--json"]);
    assert!(
        default_root.status.success(),
        "{}",
        String::from_utf8_lossy(&default_root.stderr)
    );
    let default_json: Value = serde_json::from_slice(&default_root.stdout).unwrap();
    assert_eq!(default_json["workspace_id"], PRIMARY_ID);
    assert_eq!(default_json["path"], "same.txt");
    assert!(
        default_json["patch"]["text"]
            .as_str()
            .unwrap()
            .contains("+primary edit")
    );
    let default_text = changes(&config, &["--path", "same.txt"]);
    assert!(default_text.status.success());
    assert!(
        String::from_utf8_lossy(&default_text.stdout)
            .contains(&format!("Workspace ID: {PRIMARY_ID}"))
    );

    let selected_root = changes(
        &config,
        &["--workspace", LINKED_ID, "--path", "same.txt", "--json"],
    );
    assert!(
        selected_root.status.success(),
        "{}",
        String::from_utf8_lossy(&selected_root.stderr)
    );
    let selected_json: Value = serde_json::from_slice(&selected_root.stdout).unwrap();
    assert_eq!(selected_json["workspace_id"], LINKED_ID);
    assert_eq!(selected_json["path"], "same.txt");
    assert!(
        selected_json["patch"]["text"]
            .as_str()
            .unwrap()
            .contains("+linked edit")
    );

    let history = changes(
        &config,
        &[
            "--history",
            "--workspace",
            LINKED_ID,
            "--path",
            "same.txt",
            "--json",
        ],
    );
    assert!(
        history.status.success(),
        "{}",
        String::from_utf8_lossy(&history.stderr)
    );
    let history_json: Value = serde_json::from_slice(&history.stdout).unwrap();
    assert_eq!(history_json["workspace_id"], LINKED_ID);
    assert_eq!(history_json["path"], "same.txt");
    assert!(
        history_json["managed_history"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let history_text = changes(
        &config,
        &["--history", "--workspace", LINKED_ID, "--path", "same.txt"],
    );
    assert!(history_text.status.success());
    assert!(
        String::from_utf8_lossy(&history_text.stdout)
            .contains(&format!("Workspace ID: {LINKED_ID}"))
    );

    let invalid = changes(
        &config,
        &[
            "--workspace",
            "unconfigured",
            "--path",
            "same.txt",
            "--json",
        ],
    );
    assert_eq!(invalid.status.code(), Some(3));
    let error = String::from_utf8_lossy(&invalid.stderr);
    assert!(
        error.contains("Workspace ID unconfigured is not configured"),
        "{error}"
    );
    assert!(error.contains(PRIMARY_ID), "{error}");
    assert!(error.contains(LINKED_ID), "{error}");
}
