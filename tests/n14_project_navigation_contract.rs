use codepursuit_core::{
    AccountProfileIdentity, JournalCommit, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind,
    ProviderModelIdentity, ProviderTargetV1, ProviderTransportOptionsFingerprint, ReducerAction,
    ReducerCommand, SemanticLedgerEntry, TurnInputSource, reduce,
};
use codepursuit_protocol::{CommandId, SessionId, TurnId};
use codepursuit_storage::{
    DurableCounts, SessionCatalogEntry, SessionDescriptor, SqliteRuntimeJournal,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const CREDENTIAL: &str = "CODEPURSUIT_N14_CATALOG_CREDENTIAL_MUST_NOT_BE_READ";

#[test]
fn all_lists_duplicate_ids_saved_metadata_and_initialized_empty_projects_without_writes() {
    let fixture = Fixture::new();
    let alpha = fixture.project("alpha", "duplicate-session");
    let beta = fixture.project("beta", "duplicate-session");
    let empty = fixture.project("empty", "not-started");
    let unbound = fixture.project("unbound", "unknown-session");
    fs::create_dir_all(unbound.database.parent().unwrap()).unwrap();
    drop(SqliteRuntimeJournal::create(&unbound.database, unbound.session_id.clone()).unwrap());
    seed_session(&alpha, "saved-alpha-model", Some("Repair alpha"));
    seed_session(&beta, "saved-beta-model", Some("Repair beta"));
    let before = project_snapshots(&[&alpha, &beta, &empty, &unbound]);
    let output = fixture.list();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let catalog: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(catalog["schema_version"], 1);
    assert_eq!(catalog["projects"].as_array().unwrap().len(), 4);
    assert_eq!(catalog["issues"], json!([]));
    for (project, model, preview) in [
        (&alpha, "saved-alpha-model", "Repair alpha"),
        (&beta, "saved-beta-model", "Repair beta"),
    ] {
        let listed = find_project(&catalog, &project.root);
        assert_eq!(listed["config_path"], project.config.to_str().unwrap());
        let session = &listed["sessions"][0];
        assert_eq!(session["session_id"], "duplicate-session");
        assert_eq!(session["revision"], 1);
        assert!(session["cursor"].as_u64().unwrap() > 0);
        assert!(session["lineage"].is_null());
        assert_eq!(session["first_input_preview"], preview);
        assert_eq!(session["model"], model);
        assert!(session["last_activity_milliseconds"].as_i64().is_some());
    }
    assert_eq!(find_project(&catalog, &empty.root)["sessions"], json!([]));
    let unknown = &find_project(&catalog, &unbound.root)["sessions"][0];
    for field in ["first_input_preview", "model", "last_activity_milliseconds"] {
        assert!(unknown.get(field).is_some_and(Value::is_null));
    }
    assert!(!empty.database.parent().unwrap().exists());
    assert_projects_unchanged(before);
    assert!(!String::from_utf8_lossy(&output.stdout).contains(CREDENTIAL));
}

#[test]
fn invalid_projects_report_safe_issues_and_keep_valid_projects() {
    const PRIVATE: &str = "N14_PRIVATE_CONFIG_PAYLOAD_MUST_NOT_APPEAR";
    let fixture = Fixture::new();
    let good = fixture.project("good", "good-session");
    let bad_config = fixture.project("bad-config", "bad-config-session");
    let bad_database = fixture.project("bad-database", "bad-database-session");
    fs::write(
        &bad_config.config,
        format!("{{\"provider\":\"{PRIVATE}\"}}"),
    )
    .unwrap();
    fs::create_dir_all(bad_database.database.parent().unwrap()).unwrap();
    fs::write(&bad_database.database, PRIVATE).unwrap();
    let before = project_snapshots(&[&good, &bad_config, &bad_database]);
    let output = fixture.list();
    assert_eq!(output.status.code(), Some(4));
    let catalog: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(catalog["projects"].as_array().unwrap().len(), 1);
    assert_eq!(find_project(&catalog, &good.root)["sessions"], json!([]));
    assert_eq!(catalog["issues"].as_array().unwrap().len(), 2);
    assert_eq!(
        find_issue(&catalog, &bad_config.config)["message"],
        "Workspace config is invalid"
    );
    assert_eq!(
        find_issue(&catalog, &bad_database.config)["message"],
        "Session database catalog could not be read"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains(PRIVATE));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(PRIVATE));
    let human = fixture
        .command()
        .args(["sessions", "list", "--all"])
        .output()
        .unwrap();
    assert_eq!(human.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&human.stdout).contains(good.root.to_str().unwrap()));
    assert!(String::from_utf8_lossy(&human.stderr).contains("Workspace config is invalid"));
    assert_projects_unchanged(before);
}

#[test]
fn discovery_rejects_relative_paths_mismatched_roots_and_stale_entries() {
    let fixture = Fixture::new();
    let relative_root = fixture.project("relative-root", "relative-root-session");
    let relative_database = fixture.project("relative-database", "relative-database-session");
    let mismatch = fixture.project("mismatch", "mismatch-session");
    let stale = fixture.project("stale", "stale-session");
    edit_config(&relative_root.config, |config| {
        config["workspace_root"] = json!(".")
    });
    edit_config(&relative_database.config, |config| {
        config["database_path"] = json!("session.db")
    });
    edit_config(&mismatch.config, |config| {
        config["workspace_root"] = json!(relative_root.root)
    });
    fs::remove_dir(&stale.root).unwrap();
    let missing_config = fixture
        .config_directory()
        .join("0".repeat(64))
        .join("config.json");
    fs::create_dir_all(missing_config.parent().unwrap()).unwrap();
    let before = project_snapshots(&[&relative_root, &relative_database, &mismatch, &stale]);
    let output = fixture.list();
    assert_eq!(output.status.code(), Some(4));
    let catalog: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(catalog["projects"], json!([]));
    assert_eq!(catalog["issues"].as_array().unwrap().len(), 5);
    for project in [&relative_root, &relative_database] {
        assert_eq!(
            find_issue(&catalog, &project.config)["message"],
            "Workspace config requires absolute workspace_root and database_path"
        );
    }
    assert_eq!(
        find_issue(&catalog, &mismatch.config)["message"],
        "Configured Workspace root does not match its config directory"
    );
    assert_eq!(
        find_issue(&catalog, &stale.config)["message"],
        "Configured Workspace root could not be resolved"
    );
    assert_eq!(
        find_issue(&catalog, &missing_config)["message"],
        "Workspace config is missing"
    );
    assert_projects_unchanged(before);
}

#[test]
fn discovery_is_limited_to_immediate_lowercase_workspace_keys() {
    let fixture = Fixture::new();
    let good = fixture.project("good", "good-session");
    let hidden = fixture.project("hidden", "hidden-session");
    let key = hidden
        .config
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    let nested = fixture
        .config_directory()
        .join("not-a-workspace-key")
        .join(key);
    fs::create_dir_all(nested.parent().unwrap()).unwrap();
    fs::rename(hidden.config.parent().unwrap(), &nested).unwrap();
    let uppercase = fixture.config_directory().join("A".repeat(64));
    fs::create_dir(&uppercase).unwrap();
    fs::write(uppercase.join("config.json"), b"not a config").unwrap();
    let external = fixture.root.join("external-config.json");
    fs::copy(nested.join("config.json"), &external).unwrap();
    let output = fixture.list();
    assert!(output.status.success());
    let catalog: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(catalog["projects"].as_array().unwrap().len(), 1);
    assert_eq!(find_project(&catalog, &good.root)["sessions"], json!([]));
    assert_eq!(catalog["issues"], json!([]));
}

#[test]
fn absent_config_directory_is_empty_but_an_unreadable_directory_is_an_issue() {
    let fixture = Fixture::new();
    let output = fixture.list();
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({
            "schema_version": 1, "projects": [], "issues": []
        })
    );
    assert!(!fixture.config_directory().exists());
    fs::create_dir_all(fixture.config_directory().parent().unwrap()).unwrap();
    // A non-directory is a deterministic read_dir failure, even for root test runners.
    fs::write(fixture.config_directory(), b"cannot enumerate this file").unwrap();
    let output = fixture.list();
    assert_eq!(output.status.code(), Some(4));
    let catalog: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(catalog["projects"], json!([]));
    assert_eq!(
        find_issue(&catalog, &fixture.config_directory())["message"],
        "Workspace config directory could not be read"
    );
}

#[test]
fn special_config_and_database_files_are_rejected_before_opening() {
    use rustix::fs::{CWD, Mode, mkfifoat};
    let fixture = Fixture::new();
    let config_fifo = fixture.project("config-fifo", "fifo-config-session");
    let database_fifo = fixture.project("database-fifo", "fifo-database-session");
    let dangling_database = fixture.project("dangling-database", "dangling-session");
    fs::create_dir_all(dangling_database.database.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(
        fixture.root.join("missing-database"),
        &dangling_database.database,
    )
    .unwrap();
    fs::remove_file(&config_fifo.config).unwrap();
    mkfifoat(CWD, &config_fifo.config, Mode::RUSR | Mode::WUSR).unwrap();
    fs::create_dir_all(database_fifo.database.parent().unwrap()).unwrap();
    mkfifoat(CWD, &database_fifo.database, Mode::RUSR | Mode::WUSR).unwrap();
    let mut command = fixture.command();
    command.args(["sessions", "list", "--all", "--json"]);
    let output = bounded_output(command);
    assert_eq!(output.status.code(), Some(4));
    let catalog: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(catalog["projects"], json!([]));
    assert_eq!(
        find_issue(&catalog, &config_fifo.config)["message"],
        "Workspace config is not a regular file"
    );
    assert_eq!(
        find_issue(&catalog, &database_fifo.config)["message"],
        "Session database is not a regular file"
    );
    assert_eq!(
        find_issue(&catalog, &dangling_database.config)["message"],
        "Session database could not be inspected"
    );
    assert!(!database_fifo.database.with_extension("db.cas").exists());
}

#[test]
fn incompatible_flags_and_nonterminal_resume_are_rejected_before_discovery() {
    let fixture = Fixture::new();
    for arguments in [
        vec!["sessions", "list", "--all", "--config", "missing.json"],
        vec!["sessions", "list", "--config", "missing.json", "--all"],
        vec!["sessions", "list", "--all", "--all"],
        vec!["sessions", "list", "--all", "some-session"],
        vec!["resume", "--all", "--config", "missing.json"],
        vec!["resume", "--all", "--json"],
        vec!["resume", "some-session", "--all"],
        vec!["resume", "--all", "--all"],
        vec!["resume", "--all"],
    ] {
        let output = fixture.command().args(&arguments).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty());
    }
    assert!(!fixture.config_directory().exists());
    assert!(!fixture.root.join("data").exists());
}

#[test]
fn single_config_session_json_shape_does_not_gain_catalog_metadata() {
    let fixture = Fixture::new();
    let project = fixture.project("single", "single-session");
    seed_session(&project, "saved-single-model", Some("Known request"));
    let entry = SqliteRuntimeJournal::list_sessions(&project.database)
        .unwrap()
        .remove(0);
    let output = fixture
        .command()
        .args(["sessions", "list", "--config"])
        .arg(&project.config)
        .arg("--json")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({
            "schema_version": 1,
            "configured_session_id": "single-session",
            "sessions": [{ "session_id": "single-session", "revision": entry.revision().0,
                "cursor": entry.cursor().0, "lineage": null }]
        })
    );
}

#[test]
fn ordinary_resume_uses_nearest_config_and_never_searches_other_databases_by_id() {
    let fixture = Fixture::new();
    let parent = fixture.project("parent", "outside-session");
    let nested = fixture.project("parent/nested", "nested-session");
    seed_session(&parent, "parent-model", None);
    seed_session(&nested, "nested-model", None);
    let child = nested.root.join("child");
    fs::create_dir(&child).unwrap();
    let before = project_snapshots(&[&parent, &nested]);
    let output = fixture
        .command()
        .current_dir(&child)
        .args(["resume", "outside-session"])
        .stdin(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    // Supply nonempty stdin in a second process so it reaches descriptor lookup.
    let mut command = fixture.command();
    command
        .current_dir(&child)
        .args(["resume", "outside-session"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut process = command.spawn().unwrap();
    use std::io::Write;
    process
        .stdin
        .take()
        .unwrap()
        .write_all(b"continue\n")
        .unwrap();
    let output = process.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(3));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains(nested.config.to_str().unwrap()));
    assert!(error.contains("outside-session"));
    assert!(!error.contains(parent.config.to_str().unwrap()));
    assert_projects_unchanged(before);
}

struct Fixture {
    root: PathBuf,
}

struct Project {
    root: PathBuf,
    config: PathBuf,
    database: PathBuf,
    session_id: SessionId,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let root = std::env::temp_dir().join(format!(
            "codepursuit-n14-navigation-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self { root }
    }

    fn config_directory(&self) -> PathBuf {
        self.root.join("config/codepursuit/workspaces")
    }

    fn project(&self, name: &str, session: &str) -> Project {
        let root = self.root.join(name);
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let key = format!("{:x}", Sha256::digest(root.as_os_str().as_bytes()));
        let config = self.config_directory().join(&key).join("config.json");
        let database = self
            .root
            .join("data/codepursuit/workspaces")
            .join(key)
            .join("session.db");
        let session_id = SessionId::new(session).unwrap();
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            &config,
            serde_json::to_vec(&json!({
                "schema_version": 2, "database_path": database, "workspace_root": root,
                "session_id": session_id, "workspace_id": "n14-workspace",
                "provider": { "kind": "openai", "origin": "https://provider.invalid",
                    "base_path": "/v1", "destination_fingerprint": "n14-destination",
                    "account_profile": "n14-profile", "api_revision": "2026-08-24",
                    "model": "configured-model", "transport_options_fingerprint": "n14-transport",
                    "credential_env": CREDENTIAL },
                "builtin_policy": "read_only", "approval_policy": "deny",
                "instruction_policy": "disabled", "egress": { "expires_at_unix_ms": u64::MAX }
            }))
            .unwrap(),
        )
        .unwrap();
        Project {
            root,
            config,
            database,
            session_id,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codepursuit"));
        command
            .current_dir(&self.root)
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env_remove(CREDENTIAL)
            .stdin(Stdio::null());
        command
    }

    fn list(&self) -> Output {
        self.command()
            .args(["sessions", "list", "--all", "--json"])
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

struct ProjectSnapshot {
    config_path: PathBuf,
    config_bytes: Vec<u8>,
    database_path: PathBuf,
    database_bytes: Option<Vec<u8>>,
    database_parent_exists: bool,
    session_id: SessionId,
    catalog: Option<Vec<SessionCatalogEntry>>,
    counts: Option<DurableCounts>,
}

fn optional_file_bytes(path: &Path) -> Option<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("cannot read fixture {}: {error}", path.display()),
    }
}

fn project_snapshots(projects: &[&Project]) -> Vec<ProjectSnapshot> {
    projects
        .iter()
        .map(|project| {
            let database_bytes = optional_file_bytes(&project.database);
            let catalog = database_bytes
                .as_ref()
                .and_then(|_| SqliteRuntimeJournal::list_sessions(&project.database).ok());
            let counts = catalog.as_ref().map(|_| {
                SqliteRuntimeJournal::open_read_only(&project.database, project.session_id.clone())
                    .unwrap()
                    .durable_counts()
                    .unwrap()
            });
            ProjectSnapshot {
                config_path: project.config.clone(),
                config_bytes: fs::read(&project.config).unwrap(),
                database_path: project.database.clone(),
                database_bytes,
                database_parent_exists: project.database.parent().unwrap().exists(),
                session_id: project.session_id.clone(),
                catalog,
                counts,
            }
        })
        .collect()
}

fn assert_projects_unchanged(snapshots: Vec<ProjectSnapshot>) {
    for snapshot in snapshots {
        // SQLite readers may create WAL/SHM sidecars. Verify persistent files and
        // authoritative Session state instead, without dumping database bytes.
        assert!(
            fs::read(&snapshot.config_path).unwrap() == snapshot.config_bytes,
            "config content changed: {}",
            snapshot.config_path.display()
        );
        assert!(
            optional_file_bytes(&snapshot.database_path) == snapshot.database_bytes,
            "main database content or existence changed: {}",
            snapshot.database_path.display()
        );
        assert_eq!(
            snapshot.database_path.parent().unwrap().exists(),
            snapshot.database_parent_exists,
            "database directory existence changed: {}",
            snapshot.database_path.display()
        );
        if let Some(catalog) = snapshot.catalog {
            assert!(
                SqliteRuntimeJournal::list_sessions(&snapshot.database_path).unwrap() == catalog,
                "Session catalog changed: {}",
                snapshot.database_path.display()
            );
        }
        if let Some(counts) = snapshot.counts {
            let journal =
                SqliteRuntimeJournal::open_read_only(&snapshot.database_path, snapshot.session_id)
                    .unwrap();
            assert_eq!(
                journal.durable_counts().unwrap(),
                counts,
                "durable Session counts changed: {}",
                snapshot.database_path.display()
            );
        }
    }
}

fn seed_session(project: &Project, model: &str, input: Option<&str>) {
    fs::create_dir_all(project.database.parent().unwrap()).unwrap();
    let mut journal =
        SqliteRuntimeJournal::create(&project.database, project.session_id.clone()).unwrap();
    let descriptor = SessionDescriptor::new(
        ProviderTargetV1::new(
            ProviderKind::new("openai").unwrap(),
            ProviderEndpointV1::new("https://provider.invalid", "/v1", "n14-destination").unwrap(),
            AccountProfileIdentity::profile("n14-profile").unwrap(),
            ProviderApiSurfaceV1::new("responses", "2026-08-24").unwrap(),
            ProviderModelIdentity::new(model).unwrap(),
            ProviderTransportOptionsFingerprint::new("n14-transport").unwrap(),
        ),
        "{}",
    )
    .unwrap();
    journal.bind_session_descriptor(&descriptor).unwrap();
    if let Some(input) = input {
        let turn_id = TurnId::new("n14-turn").unwrap();
        let revision = journal.projection().revision();
        let reduction = reduce(
            journal.projection(),
            ReducerCommand {
                expected_revision: revision,
                action: ReducerAction::StartTurn {
                    turn_id: turn_id.clone(),
                },
            },
        )
        .unwrap();
        assert_eq!(
            journal
                .commit(
                    CommandId::new("n14-input").unwrap(),
                    revision,
                    reduction,
                    vec![SemanticLedgerEntry::UserInputAccepted {
                        turn_id,
                        input: input.to_owned(),
                        attachments: Vec::new(),
                        source: TurnInputSource::User,
                    }]
                )
                .unwrap(),
            JournalCommit::Committed
        );
    }
}

fn edit_config(path: &Path, edit: impl FnOnce(&mut Value)) {
    let mut config: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    edit(&mut config);
    fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
}

fn find_project<'a>(catalog: &'a Value, root: &Path) -> &'a Value {
    catalog["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|project| project["workspace_root"] == root.to_str().unwrap())
        .unwrap()
}

fn find_issue<'a>(catalog: &'a Value, config: &Path) -> &'a Value {
    catalog["issues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|issue| issue["config_path"] == config.to_str().unwrap())
        .unwrap()
}

fn bounded_output(mut command: Command) -> Output {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!(
                "project discovery blocked on a special file: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
