use codepursuit::{Product, ProductConfig};
use codepursuit_platform::ProcessCancellation;
use codepursuit_storage::SqliteRuntimeJournal;
use serde_json::json;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

fn config(database: &Path) -> ProductConfig {
    ProductConfig::from_json(
        &json!({
            "schema_version": 2, "database_path": database, "session_id": "first",
            "workspace_id": "project",
            "workspace_root": database.parent().unwrap().join("project"),
            "provider": {
                "kind": "custom", "api_surface": "chat_completions",
                "origin": "http://127.0.0.1:1", "base_path": "/v1",
                "destination_fingerprint": "local", "account_profile": null,
                "api_revision": "fixture", "model": "no-network",
                "transport_options_fingerprint": "local"
            },
            "builtin_policy": "coding", "approval_policy": "auto",
            "instruction_policy": "disabled", "egress": {"expires_at_unix_ms": u64::MAX}
        })
        .to_string(),
    )
    .unwrap()
}

const CHILD_DATABASE: &str = "CODEPURSUIT_TEST_SECOND_WRITER";

#[test]
fn competing_writer() {
    let Some(database) = std::env::var_os(CHILD_DATABASE) else {
        return;
    };
    let result = Product::create_new(
        config(Path::new(&database)),
        ProcessCancellation::default(),
        |_| {},
    );
    let error = result.err().expect("this writer must fail before creation");
    println!("{error}");
}

fn rejection(database: &Path) -> String {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "competing_writer", "--nocapture"])
        .env(CHILD_DATABASE, database)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let diagnostic = String::from_utf8(output.stdout).unwrap();
    assert!(diagnostic.contains("was not created"), "{diagnostic}");
    assert!(!diagnostic.contains("codepursuit resume"), "{diagnostic}");
    diagnostic
}

fn check_alias(hard_link: bool) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("project")).unwrap();
    let database = root.join("main.db");
    let open = || {
        Product::open_or_create(config(&database), ProcessCancellation::default(), |_| {}).unwrap()
    };
    let original = open();
    let sessions = || SqliteRuntimeJournal::list_sessions(&database).unwrap();
    let before = sessions();
    assert_eq!(before.len(), 1);
    assert!(rejection(&database).contains("already has a writer"));
    let alias = root.join("alias.db");
    if hard_link {
        fs::hard_link(&database, &alias).unwrap();
    } else {
        symlink(&database, &alias).unwrap();
    }
    let error = rejection(&alias);
    assert_eq!(sessions(), before, "{error}");
    for name in [
        "alias.db.owner.lock",
        "alias.db-wal",
        "alias.db-shm",
        "alias.db.cas",
    ] {
        assert!(
            !root.join(name).try_exists().unwrap(),
            "{name} created. {error}"
        );
    }
    assert!(
        error.contains("link") && error.contains("alias.db"),
        "{error}"
    );
    drop(original);
    fs::remove_file(&alias).unwrap();
    let _reopened = open();
    assert_eq!(sessions(), before);
}

#[test]
fn symlink_does_not_insert_a_session_before_rejecting_the_second_writer() {
    check_alias(false);
}

#[test]
fn hard_link_does_not_create_a_second_wal_for_the_same_database() {
    check_alias(true);
}

#[test]
fn failed_database_path_check_does_not_suggest_resuming_an_uncreated_session() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join("project")).unwrap();
    let name = "x".repeat(300);
    let error = rejection(&temp.path().join(&name));
    assert!(error.contains(&name), "{error}");
}
