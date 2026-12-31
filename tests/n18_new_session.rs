use codepursuit::{Product, ProductConfig, ProductError, SessionRuntimeError};
use codepursuit_platform::ProcessCancellation;
use codepursuit_protocol::SessionId;
use codepursuit_storage::{SqliteJournalError, SqliteRuntimeJournal};
use rusqlite::Connection;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const CHILD_MARKER: &str = "CODEPURSUIT_N18_NEW_SESSION_CHILD";
const TEST_CREDENTIAL: &str = "CODEPURSUIT_N18_NEW_SESSION_CREDENTIAL";

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "codepursuit-n18-new-session-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::create_dir(path.join("workspace")).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn workspace(&self) -> PathBuf {
        self.path().join("workspace")
    }

    fn config(&self, database: &Path, session_id: &str) -> ProductConfig {
        ProductConfig::from_json(&self.document(database, session_id).to_string()).unwrap()
    }

    fn document(&self, database: &Path, session_id: &str) -> serde_json::Value {
        json!({
            "schema_version": 2,
            "database_path": database,
            "workspace_root": self.workspace(),
            "session_id": session_id,
            "workspace_id": "n18-new-session-workspace",
            "provider": {
                "kind": "openai",
                "origin": "https://provider.invalid",
                "base_path": "/v1",
                "destination_fingerprint": "n18-new-session-target",
                "api_revision": "n18-fixture",
                "model": "n18-new-session-model",
                "transport_options_fingerprint": "n18-new-session-transport",
                "credential_env": TEST_CREDENTIAL
            },
            "builtin_policy": "read_only",
            "approval_policy": "deny",
            "instruction_policy": "disabled",
            "egress": { "expires_at_unix_ms": u64::MAX }
        })
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn run_as_child(test_name: &str) -> bool {
    if std::env::var(CHILD_MARKER).as_deref() == Ok("1") {
        return true;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test_name, "--exact", "--nocapture"])
        .env(CHILD_MARKER, "1")
        .env(TEST_CREDENTIAL, "local-fixture-only")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

fn session_ids(database: &Path) -> Vec<SessionId> {
    SqliteRuntimeJournal::list_sessions(database)
        .unwrap()
        .into_iter()
        .map(|entry| entry.session_id().clone())
        .collect()
}

fn product_error(result: Result<Product, ProductError>) -> ProductError {
    match result {
        Err(error) => error,
        Ok(_) => panic!("Product unexpectedly initialized"),
    }
}

#[test]
fn creates_fresh_sessions_for_existing_stale_default_and_empty_databases() {
    if !run_as_child("creates_fresh_sessions_for_existing_stale_default_and_empty_databases") {
        return;
    }
    let fixture = Fixture::new();
    let database = fixture.path().join("existing.db");

    let mut existing = Product::open_or_create(
        fixture.config(&database, "existing-default"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let existing_id = existing.parts_mut().0.projection().session_id().clone();
    drop(existing);

    let mut created = Product::create_new(
        fixture.config(&database, "stale-default"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let new_id = created.parts_mut().0.projection().session_id().clone();
    assert_ne!(new_id.as_str(), "stale-default");
    assert_eq!(created.parts_mut().0.projection().revision().0, 0);
    drop(created);

    let ids = session_ids(&database);
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&existing_id));
    assert!(ids.contains(&new_id));

    assert!(matches!(
        Product::open_or_create(
            fixture.config(&database, "stale-default"),
            ProcessCancellation::default(),
            |_| {}
        ),
        Err(ProductError::Session(SessionRuntimeError::Storage(
            SqliteJournalError::SessionNotFound { .. }
        )))
    ));

    let empty_database = fixture.path().join("empty.db");
    let seed_id = SessionId::new("temporary-seed-session").unwrap();
    drop(SqliteRuntimeJournal::create(&empty_database, seed_id.clone()).unwrap());
    let connection = Connection::open(&empty_database).unwrap();
    connection
        .execute(
            "DELETE FROM runtime_projection WHERE session_id = ?1",
            [seed_id.as_str()],
        )
        .unwrap();
    connection
        .execute(
            "DELETE FROM runtime_sessions WHERE session_id = ?1",
            [seed_id.as_str()],
        )
        .unwrap();
    drop(connection);
    assert!(session_ids(&empty_database).is_empty());

    let mut empty_created = Product::create_new(
        fixture.config(&empty_database, "missing-default"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let empty_created_id = empty_created
        .parts_mut()
        .0
        .projection()
        .session_id()
        .clone();
    drop(empty_created);
    assert_eq!(session_ids(&empty_database), vec![empty_created_id]);
}

#[test]
fn reports_attempted_id_for_owner_busy_and_post_create_initialization_failure() {
    if !run_as_child("reports_attempted_id_for_owner_busy_and_post_create_initialization_failure") {
        return;
    }
    let fixture = Fixture::new();
    let database = fixture.path().join("owner.db");
    let owner = Product::open_or_create(
        fixture.config(&database, "owner-session"),
        ProcessCancellation::default(),
        |_| {},
    )
    .unwrap();
    let before = session_ids(&database);

    let busy = product_error(Product::create_new(
        fixture.config(&database, "missing-default"),
        ProcessCancellation::default(),
        |_| {},
    ));
    let ProductError::NewSession {
        session_id: busy_id,
        source: busy_source,
    } = busy
    else {
        panic!("owner conflict must retain the attempted Session ID")
    };
    assert!(matches!(
        *busy_source,
        ProductError::Session(SessionRuntimeError::OwnerBusy { .. })
    ));
    assert_ne!(busy_id.as_str(), "missing-default");
    assert!(!before.contains(&busy_id));
    assert_eq!(session_ids(&database), before);
    drop(owner);

    let cancelled_database = fixture.path().join("cancelled.db");
    let cancellation = ProcessCancellation::default();
    cancellation.cancel();
    let cancelled = product_error(Product::create_new(
        fixture.config(&cancelled_database, "cancelled-default"),
        cancellation,
        |_| {},
    ));
    let cancellation_message = cancelled.to_string();
    let ProductError::NewSession {
        session_id: cancelled_id,
        source: cancelled_source,
    } = cancelled
    else {
        panic!("post-create cancellation must retain the attempted Session ID")
    };
    assert_eq!(cancelled_source.code(), "product.startup_cancelled");
    assert!(cancellation_message.contains(cancelled_id.as_str()));
    assert_eq!(session_ids(&cancelled_database), vec![cancelled_id]);
}

#[test]
fn new_help_works_and_non_tty_new_does_not_create_a_database() {
    if !run_as_child("new_help_works_and_non_tty_new_does_not_create_a_database") {
        return;
    }
    let help = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["new", "--help"])
        .output()
        .unwrap();
    assert!(
        help.status.success(),
        "{}",
        String::from_utf8_lossy(&help.stderr)
    );

    let fixture = Fixture::new();
    let database = fixture.path().join("must-not-be-created.db");
    let config_path = fixture.path().join("config.json");
    let config_json = fixture.document(&database, "stale-default").to_string();
    fs::write(&config_path, &config_json).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codepursuit"))
        .args(["new", "--config"])
        .arg(&config_path)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(message.to_lowercase().contains("terminal"), "{message}");
    assert!(!database.exists());
    assert_eq!(fs::read_to_string(config_path).unwrap(), config_json);
}
